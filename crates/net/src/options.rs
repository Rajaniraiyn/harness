//! Client / request options. Portable fields first, then `#[cfg]`-gated
//! fields for the current OS; [`ClientOptions`] doubles as the builder.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use crate::policy::{ProxyOptions, Redirects, Timeouts};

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

/// Generates an OS module's `ClientOptionsExt`: the same setters as
/// [`setters!`], as a sealed trait implemented for [`ClientOptions`] only, so
/// the inherent API of [`ClientOptions`] is the same on every target. A
/// field's attributes (docs, `cfg`) go on both the trait method and its impl.
#[cfg(any(windows, target_vendor = "apple", target_os = "android"))]
macro_rules! os_setters {
    ($(#[$tm:meta])* { $( $(#[$m:meta])* $field:ident : $t:ty $(=> $wrap:ident)? ),* $(,)? }) => {
        $(#[$tm])*
        pub trait ClientOptionsExt: crate::options::sealed::Sealed {
            $(
                $(#[$m])*
                #[must_use]
                fn $field(self, v: $t) -> Self;
            )*
        }

        impl ClientOptionsExt for crate::ClientOptions {
            $(
                $(#[$m])*
                #[inline]
                fn $field(mut self, v: $t) -> Self {
                    self.$field = setters!(@wrap v $(, $wrap)?);
                    self
                }
            )*
        }
    };
}

#[cfg(any(windows, target_vendor = "apple", target_os = "android"))]
mod sealed {
    /// Only [`crate::ClientOptions`] implements the OS extension traits, so
    /// they can grow without breaking anyone.
    pub trait Sealed {}
    impl Sealed for crate::ClientOptions {}
}

/// Preferred HTTP version.
///
/// `Auto` lets the stack negotiate HTTP/2 via ALPN and uses HTTP/3 only for
/// origins known to support it through `Alt-Svc` discovery (`CFNetwork`'s /
/// `HttpEngine`'s own store on Apple / Android, a per-client cache on
/// Windows / Linux, persisted with [`ClientOptions::alt_svc_dir`]), so
/// UDP-hostile networks never pay a QUIC handshake timeout. A caller that
/// knows its server speaks HTTP/3 says [`Self::Http3`].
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
    /// Try HTTP/3 first for every origin, as if each advertised it,
    /// falling back to TCP. An origin whose QUIC attempt already fell back
    /// on this network is not tried again until its penalty ends or the
    /// network changes (Windows / Linux: the same broken-alternative rule
    /// as `Auto`; Apple / Android: `CFNetwork` / `HttpEngine`'s own), so a
    /// network that drops UDP costs the QUIC handshake budget (Windows:
    /// at most 2 s) once per penalty, not on every request. Android: `HttpEngine`
    /// with QUIC on, which uses it once discovered.
    Http3,
}

/// Whether a client uses networks the user asked to save data on (Apple Low
/// Data Mode, Android Data Saver, Windows near / over its data limit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConstrainedNetworks {
    /// Denied for [`qos::Qos::Background`] clients (deferrable traffic
    /// waits for a better network, as the OSes' own background transfer
    /// services do), allowed for every other class.
    #[default]
    Auto,
    /// Always allowed.
    Allow,
    /// Always denied.
    Deny,
}

/// How one request uses the client's cookie jar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CookiePolicy {
    /// As the client: the jar when [`ClientOptions::use_cookies`] is on.
    #[default]
    Inherit,
    /// No jar for this request: none sent, none stored. Where a stack
    /// cannot keep that promise (Android's `HttpURLConnection` fallback
    /// with an app-installed default `CookieHandler`) the request fails
    /// with [`crate::NetError::Unsupported`] instead.
    Skip,
}

/// Session-level options shared by every request on a [`crate::Client`],
/// and the builder that creates it ([`crate::Client::builder`] …
/// [`Self::build`]). Each option is set through its setter, which documents
/// it; OS-only options through the `ClientOptionsExt` trait of `net::windows`,
/// `net::apple` or `net::android`.
#[derive(Debug, Clone)]
#[cfg_attr(
    any(target_vendor = "apple", test, net_test_tls),
    expect(
        clippy::struct_excessive_bools,
        reason = "independent on/off knobs mirroring OS options"
    )
)]
pub struct ClientOptions {
    pub(crate) base_url: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) default_headers: DefaultHeaders,
    pub(crate) proxy: ProxyOptions,
    pub(crate) use_cookies: bool,
    pub(crate) redirects: Redirects,
    pub(crate) timeouts: Timeouts,
    pub(crate) decompress: bool,
    pub(crate) http_version: HttpVersionPref,
    pub(crate) alt_svc_dir: Option<PathBuf>,
    pub(crate) max_connections_per_host: Option<NonZeroUsize>,
    pub(crate) max_ws_message: u64,
    #[cfg(any(test, net_test_tls))]
    pub(crate) accept_invalid_certs: bool,
    pub(crate) network_qos: qos::Qos,
    pub(crate) allows_expensive: bool,
    pub(crate) constrained_networks: ConstrainedNetworks,
    #[cfg(target_vendor = "apple")]
    pub(crate) waits_for_connectivity: bool,
    #[cfg(target_vendor = "apple")]
    pub(crate) allows_cellular: bool,
    #[cfg(target_vendor = "apple")]
    pub(crate) url_cache: bool,
    #[cfg(target_os = "ios")]
    pub(crate) multipath_handover: bool,
    #[cfg(windows)]
    pub(crate) autologon: windows::Autologon,
    #[cfg(target_os = "android")]
    pub(crate) traffic_stats_tag: Option<i32>,
}

/// [`ClientOptions::default_header`]s as given. `Debug` shows their names
/// only: the values are often credentials.
#[derive(Clone, Default)]
pub(crate) struct DefaultHeaders(pub(crate) Vec<(String, String)>);

impl std::fmt::Debug for DefaultHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(name, _)| name))
            .finish()
    }
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            base_url: None,
            user_agent: None,
            default_headers: DefaultHeaders::default(),
            proxy: ProxyOptions::System,
            use_cookies: true,
            redirects: Redirects::default(),
            timeouts: Timeouts::default(),
            decompress: true,
            http_version: HttpVersionPref::Auto,
            alt_svc_dir: None,
            max_connections_per_host: None,
            max_ws_message: 16 << 20,
            #[cfg(any(test, net_test_tls))]
            accept_invalid_certs: false,
            network_qos: qos::Qos::Default,
            allows_expensive: true,
            constrained_networks: ConstrainedNetworks::Auto,
            #[cfg(target_vendor = "apple")]
            waits_for_connectivity: false,
            #[cfg(target_vendor = "apple")]
            allows_cellular: true,
            #[cfg(target_vendor = "apple")]
            url_cache: false,
            #[cfg(target_os = "ios")]
            multipath_handover: false,
            #[cfg(windows)]
            autologon: windows::Autologon::default(),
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

    /// Add a header sent unless the request sets the same one (validated
    /// by [`Self::build`]).
    #[inline]
    #[must_use]
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.0.push((name.into(), value.into()));
        self
    }

    /// Prefix for request URLs without a scheme: an absolute `http(s)` /
    /// `ws(s)` URL with a host and no query or fragment. A request path is
    /// appended after exactly one `/`, with or without its own leading `/`
    /// (`https://h/v1` + `/items` = `https://h/v1/items`, not the root).
    #[inline]
    #[must_use]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Persist learned HTTP/3 support across runs in this directory (a
    /// relative path is under the per-user cache: `%LOCALAPPDATA%`,
    /// `$XDG_CACHE_HOME` / `~/.cache`, Android `Context.getCacheDir()`).
    /// Windows / Linux: `alt-svc.txt`, read in the background from client
    /// creation and written in the background when the client drops.
    /// Android: `HttpEngine` storage (QUIC server info). Apple: unused
    /// (`CFNetwork` keeps its own). Unset = memory only.
    #[inline]
    #[must_use]
    pub fn alt_svc_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.alt_svc_dir = Some(dir.into());
        self
    }

    /// `User-Agent` (default `net/<version>`); a request header overrides it.
    #[inline]
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    /// Validate the options (headers, base URL) and create the client.
    ///
    /// # Errors
    /// [`crate::NetError::Invalid`] for a bad header or base URL;
    /// the OS backend is unavailable (e.g. no libcurl).
    #[inline]
    pub fn build(self) -> Result<crate::Client, crate::NetError> {
        crate::Client::with_options(self)
    }
}

setters!(ClientOptions {
    /// Proxy selection (default [`ProxyOptions::System`]).
    proxy: ProxyOptions,
    /// OS cookie jar (default on): `NSHTTPCookieStorage`, WinHTTP session
    /// cookies, curl in-memory engine, `java.net.CookieManager`.
    use_cookies: bool,
    /// Redirect policy (a request may override it).
    redirects: Redirects,
    /// All deadlines at once (a request may override each field).
    timeouts: Timeouts,
    /// Ask for compressed bodies and decode them natively (default on).
    /// Decoded responses have `Content-Encoding` / `Content-Length` removed.
    decompress: bool,
    /// Preferred HTTP version.
    http_version: HttpVersionPref,
    /// Concurrent connections per host (unset = OS default).
    max_connections_per_host: NonZeroUsize => Some,
    /// Largest WebSocket message `recv` assembles (default 16 MiB); a bigger
    /// one fails the socket with [`crate::NetError::BodyLimit`] (close 1009)
    /// before the receive buffer grows past it.
    max_ws_message: u64,
    /// Scheduling intent of this client's transfers. The default,
    /// [`qos::Qos::Default`], adds none: transfers run at the class of
    /// whatever drives them (the calling thread / `rt` runtime), so an
    /// interactive stream is never demoted by `net`. Mark deferrable
    /// traffic (sync, prefetch, telemetry) [`qos::Qos::Background`]: it
    /// then yields the link (Windows LEDBAT socket hint, Apple
    /// `NetworkServiceTypeBackground`, Android `IDLE` request priority) and
    /// skips data-saver networks ([`Self::constrained_networks`]).
    ///
    /// Any other class sets the backend's own transfer threads / queues to
    /// it (Apple delegate queue, Linux curl reactor, Android workers);
    /// `UserInitiated` and above also raise the request priority (Apple
    /// `ResponsiveData`, Android `HIGHEST`). Windows owns no transfer
    /// thread: the work runs on `rt` (Winsock) or as `rt` wakeups from
    /// `WinHTTP` callbacks, so CPU class there is the runtime's own.
    /// Under `Default` a backend thread is created by, and inherits the
    /// class of, the thread that starts its first transfer.
    network_qos: qos::Qos,
    /// Use networks the OS reports as expensive: Apple cellular / personal
    /// hotspot, Windows metered (fixed / variable cost) or roaming, Android
    /// metered. Default `true` (every OS's default).
    allows_expensive: bool,
    /// Use networks the user asked to save data on: Apple Low Data Mode,
    /// Android Data Saver (unless the app is exempt), Windows near / over its
    /// data limit. Default [`ConstrainedNetworks::Auto`].
    ///
    /// A denied request fails with [`crate::NetError::Connect`] (Apple:
    /// natively, or waits under `waits_for_connectivity`; Windows / Android:
    /// one OS query when the request starts, only while something is
    /// denied). A cost the OS cannot report counts as allowed on every
    /// backend; Linux has no cheap signal and always allows.
    constrained_networks: ConstrainedNetworks,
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

    /// [`Self::allows_expensive`] / [`Self::constrained_networks`] resolved.
    #[cfg(any(not(target_os = "linux"), test))]
    pub(crate) fn network_access(&self) -> NetworkAccess {
        NetworkAccess {
            expensive: self.allows_expensive,
            constrained: match self.constrained_networks {
                ConstrainedNetworks::Auto => self.network_qos != qos::Qos::Background,
                ConstrainedNetworks::Allow => true,
                ConstrainedNetworks::Deny => false,
            },
        }
    }
}

/// Effective data-cost policy (`true` = may use such a network); also the
/// OS-reported cost of a network (`true` = it is one) for [`Self::deny`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) struct NetworkAccess {
    pub expensive: bool,
    pub constrained: bool,
}

#[cfg(any(not(target_os = "linux"), test))]
impl NetworkAccess {
    /// Nothing denied: no OS query needed.
    #[cfg(any(windows, target_os = "android", test))]
    pub(crate) const fn all(self) -> bool {
        self.expensive && self.constrained
    }

    /// Why `self` rules out a network with the OS-reported `cost` (`None` =
    /// allowed). Backends only collect the signals; one the OS cannot
    /// report counts as `false` (allowed).
    #[cfg(any(windows, target_os = "android"))]
    pub(crate) const fn deny(self, cost: NetworkAccess) -> Option<&'static str> {
        if cost.constrained && !self.constrained {
            Some("network is constrained: data saver / near its data limit (constrained_networks)")
        } else if cost.expensive && !self.expensive {
            Some("network is expensive: metered / roaming (allows_expensive = false)")
        } else {
            None
        }
    }
}

/// Apple-only options (`net::apple`).
#[cfg(target_vendor = "apple")]
pub(crate) mod apple {
    os_setters!(
        /// `NSURLSessionConfiguration` knobs with no portable counterpart.
        {
            /// Wait for connectivity instead of failing (`waitsForConnectivity`;
            /// default off).
            waits_for_connectivity: bool,
            /// Allow cellular interfaces at all (`allowsCellularAccess`;
            /// default on). Finer than the portable
            /// [`ClientOptions::allows_expensive`](crate::ClientOptions::allows_expensive),
            /// which also covers personal hotspots and is the knob to prefer.
            allows_cellular: bool,
            /// Use the shared `NSURLCache` (default off: an ephemeral
            /// session, no cache).
            url_cache: bool,
            /// iOS: Multipath TCP handover between Wi-Fi and cellular (needs
            /// the Multipath entitlement; default off).
            #[cfg(target_os = "ios")]
            multipath_handover: bool,
        }
    );
}

/// Windows-only options (`net::windows`).
#[cfg(windows)]
pub(crate) mod windows {
    /// `WINHTTP_OPTION_AUTOLOGON_POLICY`: when to send default credentials.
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

    os_setters!(
        /// Options with no portable counterpart.
        {
            /// When to send the logged-on user's credentials (Negotiate / NTLM;
            /// default [`Autologon::Intranet`]).
            autologon: Autologon,
        }
    );
}

/// Android-only options (`net::android`).
#[cfg(target_os = "android")]
pub(crate) mod android {
    os_setters!(
        /// Options with no portable counterpart.
        {
            /// `TrafficStats` tag for this client's sockets (default none).
            traffic_stats_tag: i32 => Some,
        }
    );
}

/// Per-request overrides of [`ClientOptions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    /// `None` = the client's.
    pub(crate) redirects: Option<Redirects>,
    pub(crate) timeouts: Timeouts,
    pub(crate) cookies: CookiePolicy,
}

impl RequestOptions {
    /// No overrides.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
}

setters!(RequestOptions {
    /// Redirect policy instead of the client's.
    redirects: Redirects => Some,
    /// Timeouts; unset fields fall back to the client's.
    timeouts: Timeouts,
    /// Cookie jar use (a request can opt out, never back in).
    cookies: CookiePolicy,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setters_set_and_defaults_hold() {
        let opts = ClientOptions::default();
        assert_eq!(opts.http_version, HttpVersionPref::Auto, "auto");
        assert!(matches!(opts.proxy, ProxyOptions::System), "system proxy");
        let secs = Duration::from_secs;
        let opts = ClientOptions::default()
            .timeout(secs(3))
            .connect_timeout(secs(1));
        assert_eq!(
            (
                opts.timeouts.total,
                opts.timeouts.connect,
                opts.timeouts.idle
            ),
            (Some(secs(3)), Some(secs(1)), None),
            "one deadline each"
        );
        let req = RequestOptions::default()
            .redirects(Redirects::NONE)
            .cookies(CookiePolicy::Skip)
            .timeout(secs(1));
        assert_eq!(req.redirects, Some(Redirects::NONE), "redirects");
        assert_eq!(req.cookies, CookiePolicy::Skip, "cookies");
        assert_eq!(req.timeouts.total, Some(secs(1)), "total");
    }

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
            .constrained_networks(ConstrainedNetworks::Allow)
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

#[cfg(any(test, net_test_tls))]
setters!(ClientOptions {
    /// Accept any server certificate (test servers only).
    accept_invalid_certs: bool,
});

impl ClientOptions {
    /// Whether certificate verification is off: `false` and constant in
    /// shipping builds, so every backend's skip path is compiled out.
    #[cfg(not(target_os = "android"))]
    #[cfg_attr(
        not(any(test, net_test_tls)),
        expect(clippy::unused_self, reason = "constant in shipping builds")
    )]
    #[must_use]
    pub(crate) const fn accepts_invalid_certs(&self) -> bool {
        #[cfg(any(test, net_test_tls))]
        return self.accept_invalid_certs;
        #[cfg(not(any(test, net_test_tls)))]
        false
    }
}
