//! Client / request options. Portable fields first, then `#[cfg]`-gated
//! fields for the current OS; [`ClientOptions`] doubles as the builder.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use crate::policy::{ProxyOptions, Redirects, Timeouts};
use crate::reactor::{DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER};

/// Generates `fn field(self, v) -> Self` setters; `=> Some` wraps in `Some`.
macro_rules! setters {
    ($ty:ty { $( $(#[$m:meta])* $field:ident : $t:ty $(=> $wrap:ident)? ),* $(,)? }) => {
        impl $ty {
            $(
                $(#[$m])*
                #[inline]
                #[must_use]
                pub fn $field(mut self, v: $t) -> Self {
                    self.$field = setters!(@wrap v $(, $wrap)?);
                    self
                }
            )*
        }
    };
    (@wrap $v:ident) => { $v };
    (@wrap $v:ident, $wrap:ident) => { $wrap($v) };
}

/// Preferred HTTP version.
///
/// `Auto` lets the stack negotiate HTTP/2 via ALPN and uses HTTP/3 only for
/// origins known to support it — [`ClientOptions::h3_hints`] plus `Alt-Svc`
/// discovery (`CFNetwork`'s / `HttpEngine`'s own store on Apple / Android, a
/// per-client cache on Windows / Linux) — so UDP-hostile networks never pay
/// a QUIC handshake timeout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HttpVersionPref {
    /// HTTP/2 when offered, HTTP/3 after Alt-Svc discovery.
    #[default]
    Auto,
    /// HTTP/1.1 only.
    Http1,
    /// HTTP/2 (TLS ALPN), falling back to 1.1.
    Http2,
    /// Try HTTP/3 first for every origin, falling back to TCP.
    Http3,
}

/// `WINHTTP_OPTION_AUTOLOGON_POLICY`: when to send default credentials.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Autologon {
    /// Intranet hosts only (WinHTTP default).
    #[default]
    Intranet,
    /// Never.
    Never,
    /// Any host.
    Always,
}

/// Windows: how [`ProxyOptions::System`] is resolved.
///
/// `WinHTTP`'s automatic-proxy session evaluates the system configuration
/// (WPAD / PAC / static + bypass list) for every request, ~60 µs of
/// serialized work that caps a process near 10k requests/s. Other OSes
/// resolve natively and cheaply (`CFNetwork`, libcurl, `HttpEngine`), so
/// the knob is Windows-only.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProxyResolution {
    /// Every URL separately, exactly as `WinHTTP` does (a PAC script may
    /// pick a proxy per path).
    #[default]
    PerUrl,
    /// Once per origin (scheme, host, port), cached for 5 minutes (64
    /// origins), with failover along the resolved list (proxies, `DIRECT`)
    /// and a 5-minute penalty for proxies that refuse connections.
    PerOrigin,
}

/// Windows: which stack carries a client's HTTP/1.1, HTTP/2 and WebSocket
/// traffic.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Transport {
    /// `WinHTTP` for everything.
    #[default]
    WinHttp,
    /// `net`'s own HTTP/1.1, HTTP/2 and WebSocket framing over Winsock on
    /// `rt`'s reactor, with TLS from `SChannel` (SSPI): no `WinHTTP` threads,
    /// lower per-request CPU. HTTP/3, explicit proxies, system proxies that
    /// resolve to a proxy (resolved once per origin) and `Negotiate` / `NTLM`
    /// challenges still go through `WinHTTP`, with identical semantics.
    /// Built with the `native` cargo feature (default); without it this
    /// selects `WinHTTP`.
    Native,
}

/// Windows, [`Transport::Native`]: which TLS record layer protects
/// application data (both use `SChannel` for the handshake, certificate
/// validation and session resumption).
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TlsRecords {
    /// `EncryptMessage` / `DecryptMessage` (TLS 1.2 and 1.3).
    #[default]
    Sspi,
    /// Experimental: TLS 1.3 handshake in `SChannel` message mode, records
    /// sealed with `BCrypt` AEAD by `net`; servers without TLS 1.3 fall back
    /// to [`Self::Sspi`] (remembered per origin).
    Bcrypt,
}

/// Session-level options shared by every request on a [`crate::Client`].
#[derive(Debug, Clone)]
#[non_exhaustive]
#[cfg_attr(
    any(
        target_vendor = "apple",
        all(target_os = "linux", not(target_os = "android"))
    ),
    expect(
        clippy::struct_excessive_bools,
        reason = "independent on/off knobs mirroring OS options"
    )
)]
pub struct ClientOptions {
    /// Prefix for request URLs without a scheme.
    pub base_url: Option<String>,
    /// `User-Agent` (default `net/<version>`); a request header overrides it.
    pub user_agent: Option<String>,
    /// Sent unless the request sets the same header.
    pub default_headers: Vec<(String, String)>,
    /// Proxy selection.
    pub proxy: ProxyOptions,
    /// OS cookie jar: `NSHTTPCookieStorage`, WinHTTP session cookies, curl
    /// in-memory engine, `java.net.CookieManager`.
    pub use_cookies: bool,
    /// Redirect policy (a request may override it).
    pub redirects: Redirects,
    /// Deadlines (a request may override each field).
    pub timeouts: Timeouts,
    /// Ask for compressed bodies and decode them natively. Decoded responses
    /// have `Content-Encoding` / `Content-Length` removed.
    pub decompress: bool,
    /// Preferred HTTP version.
    pub http_version: HttpVersionPref,
    /// Origins known to speak HTTP/3 (`https://host[:port]`; a bare host
    /// means `https`), tried over QUIC from the first request under `Auto`
    /// with TCP fallback: Apple `assumesHTTP3Capable`, curl `HTTP_VERSION_3`,
    /// WinHTTP `HTTP3`, Android `addQuicHint` (`HttpEngine`s are shared by clients with the same engine-level settings: the
    /// first client to send sets it). Unparsable entries are ignored.
    pub h3_hints: Vec<String>,
    /// Persist learned HTTP/3 support across runs in this directory (a
    /// relative path is under the per-user cache: `%LOCALAPPDATA%`,
    /// `$XDG_CACHE_HOME` / `~/.cache`, Android `Context.getCacheDir()`).
    /// Windows / Linux: `alt-svc.txt`, read on first request, written when
    /// the client drops. Android: `HttpEngine` storage (QUIC server info).
    /// Apple: unused (`CFNetwork` keeps its own). `None` = memory only.
    pub alt_svc_dir: Option<PathBuf>,
    /// Concurrent connections per host (`None` = OS default).
    pub max_connections_per_host: Option<NonZeroUsize>,
    /// Cap on *buffered, unread* body bytes; exceeding it fails the body
    /// with [`crate::NetError::BodyLimit`] and cancels the transfer.
    pub max_response_buffer: Option<u64>,
    /// Largest WebSocket message `recv` assembles (default 16 MiB); a bigger
    /// one fails the socket with [`crate::NetError::BodyLimit`] (close 1009)
    /// before the receive buffer grows past it.
    pub max_ws_message: u64,
    /// Skip TLS verification (explicit escape hatch).
    pub insecure_skip_verify: bool,
    /// Pause the OS read at this many buffered bytes (`0` = unbounded).
    pub body_high_water: usize,
    /// Resume once buffered bytes fall to this (clamped below high-water).
    pub body_low_water: usize,
    /// Scheduling class for transfer threads / queues.
    pub network_qos: qos::Qos,
    /// Use networks the OS reports as expensive: Apple cellular / personal
    /// hotspot, Windows metered (fixed / variable cost) or roaming, Android
    /// metered. `None` = allowed (every OS's default).
    pub allows_expensive: Option<bool>,
    /// Use networks the user asked to save data on: Apple Low Data Mode,
    /// Android Data Saver (unless the app is exempt), Windows near / over its
    /// data limit. `None` = denied for [`qos::Qos::Background`] (deferrable
    /// traffic waits for a better network, as the OSes' own background
    /// transfer services do), allowed otherwise.
    ///
    /// A denied request fails with [`crate::NetError::Connect`] (Apple:
    /// natively, or waits under `waits_for_connectivity`; Windows / Android:
    /// one OS query when the request starts, only while something is
    /// denied). Linux has no cheap signal and always allows.
    pub allows_constrained: Option<bool>,
    /// Apple: wait for connectivity instead of failing (`waitsForConnectivity`).
    #[cfg(target_vendor = "apple")]
    pub waits_for_connectivity: bool,
    /// Apple: allow cellular interfaces.
    #[cfg(target_vendor = "apple")]
    pub allows_cellular: bool,
    /// Apple: use the shared `NSURLCache` (off = ephemeral session, no cache).
    #[cfg(target_vendor = "apple")]
    pub url_cache: bool,
    /// iOS: Multipath TCP handover between Wi-Fi and cellular (needs the
    /// Multipath entitlement; off by default).
    #[cfg(target_os = "ios")]
    pub multipath_handover: bool,
    /// Windows: default-credential policy.
    #[cfg(windows)]
    pub autologon: Autologon,
    /// Windows: system proxy resolution granularity.
    #[cfg(windows)]
    pub proxy_resolution: ProxyResolution,
    /// Windows: HTTP stack (default `WinHTTP`).
    #[cfg(windows)]
    pub windows_transport: Transport,
    /// Windows, native transport: TLS record layer.
    #[cfg(windows)]
    pub windows_tls_records: TlsRecords,
    /// Linux: `CURLOPT_TCP_KEEPALIVE`.
    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    pub tcp_keepalive: bool,
    /// Android: `TrafficStats` tag for this client's sockets.
    #[cfg(target_os = "android")]
    pub traffic_stats_tag: Option<i32>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            base_url: None,
            user_agent: None,
            default_headers: Vec::new(),
            proxy: ProxyOptions::System,
            use_cookies: true,
            redirects: Redirects::default(),
            timeouts: Timeouts::default(),
            decompress: true,
            http_version: HttpVersionPref::Auto,
            h3_hints: Vec::new(),
            alt_svc_dir: None,
            max_connections_per_host: None,
            max_response_buffer: None,
            max_ws_message: 16 << 20,
            insecure_skip_verify: false,
            body_high_water: DEFAULT_HIGH_WATER,
            body_low_water: DEFAULT_LOW_WATER,
            network_qos: qos::Qos::Utility,
            allows_expensive: None,
            allows_constrained: None,
            #[cfg(target_vendor = "apple")]
            waits_for_connectivity: false,
            #[cfg(target_vendor = "apple")]
            allows_cellular: true,
            #[cfg(target_vendor = "apple")]
            url_cache: false,
            #[cfg(target_os = "ios")]
            multipath_handover: false,
            #[cfg(windows)]
            autologon: Autologon::default(),
            #[cfg(windows)]
            proxy_resolution: ProxyResolution::PerUrl,
            #[cfg(windows)]
            windows_transport: Transport::WinHttp,
            #[cfg(windows)]
            windows_tls_records: TlsRecords::Sspi,
            #[cfg(all(target_os = "linux", not(target_os = "android")))]
            tcp_keepalive: true,
            #[cfg(target_os = "android")]
            traffic_stats_tag: None,
        }
    }
}

impl ClientOptions {
    /// Defaults (same as [`crate::Client::builder`]).
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a default header (validated by [`Self::build`]).
    #[inline]
    #[must_use]
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.push((name.into(), value.into()));
        self
    }

    /// Prefix for scheme-less request URLs.
    #[inline]
    #[must_use]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Add an origin known to speak HTTP/3 (see [`Self::h3_hints`]).
    #[inline]
    #[must_use]
    pub fn h3_hint(mut self, origin: impl Into<String>) -> Self {
        self.h3_hints.push(origin.into());
        self
    }

    /// Persist learned HTTP/3 support (see [`Self::alt_svc_dir`]).
    #[inline]
    #[must_use]
    pub fn alt_svc_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.alt_svc_dir = Some(dir.into());
        self
    }

    /// `User-Agent` header.
    #[inline]
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    /// Validate and create the client.
    ///
    /// # Errors
    /// See [`crate::Client::with_options`].
    #[inline]
    pub fn build(self) -> Result<crate::Client, crate::NetError> {
        crate::Client::with_options(self)
    }
}

setters!(ClientOptions {
    /// Proxy selection.
    proxy: ProxyOptions,
    /// OS cookie jar on / off.
    use_cookies: bool,
    /// Redirect policy.
    redirects: Redirects,
    /// All deadlines at once.
    timeouts: Timeouts,
    /// Native decompression.
    decompress: bool,
    /// Preferred HTTP version.
    http_version: HttpVersionPref,
    /// Connections per host.
    max_connections_per_host: NonZeroUsize => Some,
    /// Buffered-body cap.
    max_response_buffer: u64 => Some,
    /// WebSocket message cap.
    max_ws_message: u64,
    /// Skip TLS verification.
    insecure_skip_verify: bool,
    /// Backpressure high-water mark.
    body_high_water: usize,
    /// Backpressure low-water mark.
    body_low_water: usize,
    /// Transfer QoS.
    network_qos: qos::Qos,
    /// Expensive-network access.
    allows_expensive: bool => Some,
    /// Data-saver (constrained) network access.
    allows_constrained: bool => Some,
});

impl ClientOptions {
    /// Whole-exchange deadline.
    #[inline]
    #[must_use]
    pub fn timeout(mut self, v: Duration) -> Self {
        self.timeouts.total = Some(v);
        self
    }

    /// Connect deadline.
    #[inline]
    #[must_use]
    pub fn connect_timeout(mut self, v: Duration) -> Self {
        self.timeouts.connect = Some(v);
        self
    }

    /// Idle (between bytes) deadline.
    #[inline]
    #[must_use]
    pub fn idle_timeout(mut self, v: Duration) -> Self {
        self.timeouts.idle = Some(v);
        self
    }

    /// [`Self::allows_expensive`] / [`Self::allows_constrained`] with `None` resolved.
    #[cfg_attr(
        all(target_os = "linux", not(target_os = "android"), not(test)),
        expect(dead_code, reason = "no cheap network-cost signal on Linux")
    )]
    pub(crate) fn network_access(&self) -> NetworkAccess {
        NetworkAccess {
            expensive: self.allows_expensive.unwrap_or(true),
            constrained: self
                .allows_constrained
                .unwrap_or(self.network_qos != qos::Qos::Background),
        }
    }
}

/// Effective data-cost policy (`true` = may use such a network).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    all(target_os = "linux", not(target_os = "android"), not(test)),
    expect(dead_code, reason = "no cheap network-cost signal on Linux")
)]
pub(crate) struct NetworkAccess {
    pub expensive: bool,
    pub constrained: bool,
}

impl NetworkAccess {
    /// Nothing denied: no OS query needed.
    #[cfg_attr(
        all(
            any(
                target_vendor = "apple",
                all(target_os = "linux", not(target_os = "android"))
            ),
            not(test)
        ),
        expect(dead_code, reason = "Apple enforces natively; Linux has no signal")
    )]
    pub(crate) const fn all(self) -> bool {
        self.expensive && self.constrained
    }
}

#[cfg(target_vendor = "apple")]
setters!(ClientOptions {
    /// `waitsForConnectivity`.
    waits_for_connectivity: bool,
    /// Cellular access.
    allows_cellular: bool,
    /// Shared `NSURLCache`.
    url_cache: bool,
});

#[cfg(target_os = "ios")]
setters!(ClientOptions {
    /// Multipath TCP handover.
    multipath_handover: bool,
});

#[cfg(windows)]
setters!(ClientOptions {
    /// Default-credential policy.
    autologon: Autologon,
    /// System proxy resolution granularity.
    proxy_resolution: ProxyResolution,
    /// HTTP stack.
    windows_transport: Transport,
    /// Native TLS record layer.
    windows_tls_records: TlsRecords,
});

#[cfg(all(target_os = "linux", not(target_os = "android")))]
setters!(ClientOptions {
    /// `CURLOPT_TCP_KEEPALIVE`.
    tcp_keepalive: bool,
});

#[cfg(target_os = "android")]
setters!(ClientOptions {
    /// `TrafficStats` tag.
    traffic_stats_tag: i32 => Some,
});

/// Per-request overrides of [`ClientOptions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestOptions {
    /// Redirect policy (`None` = client's).
    pub redirects: Option<Redirects>,
    /// Deadlines; unset fields fall back to the client's.
    pub timeouts: Timeouts,
    /// Skip the cookie jar for this request (`false` never re-enables a
    /// client with cookies off).
    pub skip_cookies: bool,
    /// Linux: `CURLOPT_FORBID_REUSE` — close the connection afterwards.
    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    pub forbid_reuse: bool,
}

impl RequestOptions {
    /// No overrides.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
}

setters!(RequestOptions {
    /// Redirect policy.
    redirects: Redirects => Some,
    /// Deadlines.
    timeouts: Timeouts,
    /// Bypass the cookie jar.
    skip_cookies: bool,
});

impl RequestOptions {
    /// Whole-exchange deadline.
    #[inline]
    #[must_use]
    pub fn timeout(mut self, v: Duration) -> Self {
        self.timeouts.total = Some(v);
        self
    }
}

#[cfg(all(target_os = "linux", not(target_os = "android")))]
setters!(RequestOptions {
    /// `CURLOPT_FORBID_REUSE`.
    forbid_reuse: bool,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_access_defaults() {
        let auto = ClientOptions::default().network_access();
        assert!(auto.all(), "foreground clients use every network");
        let bg = ClientOptions::default()
            .network_qos(qos::Qos::Background)
            .network_access();
        assert_eq!(
            bg,
            NetworkAccess {
                expensive: true,
                constrained: false
            },
            "background traffic honours data saver"
        );
        let explicit = ClientOptions::default()
            .network_qos(qos::Qos::Background)
            .allows_constrained(true)
            .allows_expensive(false)
            .network_access();
        assert_eq!(
            explicit,
            NetworkAccess {
                expensive: false,
                constrained: true
            }
        );
    }
}
