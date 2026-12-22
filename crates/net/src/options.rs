//! Client and request options. [`ClientOptions`] doubles as the builder;
//! OS-only setters live on sealed `ClientOptionsExt` traits so the inherent
//! API is the same on every target.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::policy::{ProxyOptions, Redirects, Timeouts};
use crate::transport::{Custom, Transport};

/// `fn field(self, v) -> Self` setters; `=> Some` wraps the value.
macro_rules! setters {
    ($ty:ty { $( $(#[$m:meta])* $field:ident : $t:ty $(=> $wrap:ident)? ),* $(,)? }) => {
        impl $ty {
            $(
                $(#[$m])*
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

/// An OS module's sealed `ClientOptionsExt` with [`setters!`]-style methods.
#[cfg(any(windows, target_vendor = "apple"))]
macro_rules! os_setters {
    ($(#[$tm:meta])* { $( $(#[$m:meta])* $field:ident : $t:ty ),* $(,)? }) => {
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
                fn $field(mut self, v: $t) -> Self {
                    self.$field = v;
                    self
                }
            )*
        }
    };
}

#[cfg(any(windows, target_vendor = "apple"))]
mod sealed {
    /// Only [`crate::ClientOptions`] implements the OS extension traits.
    pub trait Sealed {}
    impl Sealed for crate::ClientOptions {}
}

/// Preferred HTTP version.
///
/// `Auto` negotiates HTTP/2 via ALPN and uses HTTP/3 only for origins known
/// to support it (`CFNetwork`'s own store on Apple; a per-client Alt-Svc
/// cache on Windows / Linux, persisted with [`ClientOptions::alt_svc_dir`]),
/// so UDP-hostile networks never pay a QUIC handshake timeout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HttpVersionPref {
    /// HTTP/2 when offered, HTTP/3 after Alt-Svc discovery.
    #[default]
    Auto,
    /// HTTP/1.1 only (Apple: [`crate::NetError::Unsupported`]).
    Http1,
    /// HTTP/2 (TLS ALPN), falling back to 1.1.
    Http2,
    /// Try HTTP/3 first for every origin, falling back to TCP; an origin
    /// whose QUIC attempt already fell back on this network is not tried
    /// again until its penalty ends or the network changes.
    Http3,
}

/// Whether a client uses networks the user asked to save data on (Apple Low
/// Data Mode, Windows near / over its data limit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConstrainedNetworks {
    /// Denied for [`qos::Qos::Background`] clients, allowed otherwise.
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
    /// No jar for this request: none sent, none stored.
    Skip,
}

/// Session-level options shared by every request on a [`crate::Client`],
/// and its builder ([`crate::Client::builder`] … [`Self::build`]).
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent on/off knobs mirroring OS options"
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
    pub(crate) accept_invalid_certs: bool,
    pub(crate) network_qos: qos::Qos,
    pub(crate) allows_expensive: bool,
    pub(crate) constrained_networks: ConstrainedNetworks,
    pub(crate) transport: Option<Custom>,
    #[cfg(target_vendor = "apple")]
    pub(crate) waits_for_connectivity: bool,
    #[cfg(target_vendor = "apple")]
    pub(crate) allows_cellular: bool,
    #[cfg(target_vendor = "apple")]
    pub(crate) url_cache: bool,
    #[cfg(windows)]
    pub(crate) autologon: windows::Autologon,
}

/// [`ClientOptions::default_header`]s as given. `Debug` shows the names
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
            accept_invalid_certs: false,
            network_qos: qos::Qos::Default,
            allows_expensive: true,
            constrained_networks: ConstrainedNetworks::Auto,
            transport: None,
            #[cfg(target_vendor = "apple")]
            waits_for_connectivity: false,
            #[cfg(target_vendor = "apple")]
            allows_cellular: true,
            #[cfg(target_vendor = "apple")]
            url_cache: false,
            #[cfg(windows)]
            autologon: windows::Autologon::default(),
        }
    }
}

impl ClientOptions {
    /// Defaults (same as [`crate::Client::builder`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a header sent unless the request sets the same name (validated
    /// by [`Self::build`]; repeated names are all sent).
    #[must_use]
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.0.push((name.into(), value.into()));
        self
    }

    /// Prefix for request URLs without a scheme: an absolute `http(s)` /
    /// `ws(s)` URL with a host and no query or fragment. A request path is
    /// appended after exactly one `/` (`https://h/v1` + `/items` =
    /// `https://h/v1/items`).
    #[must_use]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Persist learned HTTP/3 support in this directory (relative = under
    /// the per-user cache: `%LOCALAPPDATA%`, `$XDG_CACHE_HOME` or
    /// `~/.cache`). Windows / Linux only; read in the background at client
    /// creation, written in the background when the last clone drops.
    #[must_use]
    pub fn alt_svc_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.alt_svc_dir = Some(dir.into());
        self
    }

    /// `User-Agent` (default `net/<version>`); a request header overrides it.
    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    /// Drive requests through `transport` instead of the platform backend
    /// (the simulator's scripted servers, a test double).
    #[must_use]
    pub fn transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = Some(Custom(transport));
        self
    }

    /// Whole-exchange deadline.
    #[must_use]
    pub fn timeout(mut self, v: Duration) -> Self {
        self.timeouts.total = Some(v);
        self
    }

    /// Connect deadline.
    #[must_use]
    pub fn connect_timeout(mut self, v: Duration) -> Self {
        self.timeouts.connect = Some(v);
        self
    }

    /// No-progress deadline.
    #[must_use]
    pub fn idle_timeout(mut self, v: Duration) -> Self {
        self.timeouts.idle = Some(v);
        self
    }

    /// Validate (headers, base URL) and create the client.
    ///
    /// # Errors
    /// [`crate::NetError::Invalid`] for a bad header or base URL; the
    /// platform backend is unavailable (e.g. no libcurl).
    pub fn build(self) -> Result<crate::Client, crate::NetError> {
        crate::Client::with_options(self)
    }

    /// [`Self::allows_expensive`] / [`Self::constrained_networks`] resolved.
    #[cfg_attr(
        not(any(windows, target_vendor = "apple", test)),
        expect(dead_code, reason = "Windows and Apple check the cost")
    )]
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

setters!(ClientOptions {
    /// Proxy selection (default [`ProxyOptions::System`]).
    proxy: ProxyOptions,
    /// The OS cookie jar (default on): `NSHTTPCookieStorage`, `WinHTTP`
    /// session cookies, curl's in-memory engine.
    use_cookies: bool,
    /// Redirect policy (a request may override it).
    redirects: Redirects,
    /// All deadlines at once (a request may override each field).
    timeouts: Timeouts,
    /// Ask for compressed bodies and decode them natively (default on);
    /// decoded responses lose `Content-Encoding` / `Content-Length`.
    decompress: bool,
    /// Preferred HTTP version.
    http_version: HttpVersionPref,
    /// Concurrent connections per host (unset = OS default).
    max_connections_per_host: NonZeroUsize => Some,
    /// Largest `WebSocket` message `recv` assembles (default 16 MiB); a
    /// bigger one fails the socket with [`crate::NetError::BodyLimit`]
    /// (close 1009) before the buffer grows past it.
    max_ws_message: u64,
    /// Scheduling intent of this client's transfers. `Default` adds none.
    /// `Background` yields the link where the OS can (LEDBAT, Apple
    /// background service type) and skips data-saver networks; other
    /// classes set the backend's own transfer thread or queue to it.
    network_qos: qos::Qos,
    /// Use networks the OS reports as expensive (metered, roaming,
    /// cellular). Default `true`.
    allows_expensive: bool,
    /// Use networks the user asked to save data on. A denied request fails
    /// with [`crate::NetError::Connect`]; Linux has no signal and allows.
    constrained_networks: ConstrainedNetworks,
    /// Accept any server certificate (local test servers only; never in
    /// production).
    accept_invalid_certs: bool,
});

/// Effective data-cost policy (`true` = may use such a network); also the
/// OS-reported cost of a network (`true` = it is one) for [`Self::deny`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetworkAccess {
    pub expensive: bool,
    pub constrained: bool,
}

impl NetworkAccess {
    /// Nothing denied: no OS query needed.
    #[cfg_attr(
        not(any(windows, test)),
        expect(dead_code, reason = "Windows checks the cost")
    )]
    pub(crate) const fn all(self) -> bool {
        self.expensive && self.constrained
    }

    /// Why `self` rules out a network with the OS-reported `cost` (`None`
    /// = allowed).
    #[cfg_attr(
        not(any(windows, test)),
        expect(dead_code, reason = "Windows checks the cost")
    )]
    pub(crate) const fn deny(self, cost: Self) -> Option<&'static str> {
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
            /// Wait for connectivity instead of failing (`waitsForConnectivity`; default off).
            waits_for_connectivity: bool,
            /// Allow cellular interfaces at all (`allowsCellularAccess`; default on).
            allows_cellular: bool,
            /// Use the shared `NSURLCache` (default off: an ephemeral session).
            url_cache: bool,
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
        /// Intranet hosts only (`WinHTTP` default).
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
            /// When to send the logged-on user's credentials (Negotiate / NTLM).
            autologon: Autologon,
        }
    );
}

/// Per-request overrides of [`ClientOptions`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    pub(crate) redirects: Option<Redirects>,
    pub(crate) timeouts: Timeouts,
    pub(crate) cookies: CookiePolicy,
}

impl RequestOptions {
    /// No overrides.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whole-exchange deadline.
    #[must_use]
    pub fn timeout(mut self, v: Duration) -> Self {
        self.timeouts.total = Some(v);
        self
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setters_set_and_defaults_hold() {
        let opts = ClientOptions::default();
        assert_eq!(opts.http_version, HttpVersionPref::Auto);
        assert!(matches!(opts.proxy, ProxyOptions::System));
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
            (Some(secs(3)), Some(secs(1)), None)
        );
        let req = RequestOptions::default()
            .redirects(Redirects::NONE)
            .cookies(CookiePolicy::Skip)
            .timeout(secs(1));
        assert_eq!(req.redirects, Some(Redirects::NONE));
        assert_eq!(req.cookies, CookiePolicy::Skip);
        assert_eq!(req.timeouts.total, Some(secs(1)));
    }

    #[test]
    fn network_access_defaults() {
        assert!(ClientOptions::default().network_access().all());
        let bg = ClientOptions::default()
            .network_qos(qos::Qos::Background)
            .network_access();
        assert_eq!(
            bg,
            NetworkAccess {
                expensive: true,
                constrained: false
            }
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
        let metered = NetworkAccess {
            expensive: true,
            constrained: false,
        };
        assert!(explicit.deny(metered).is_some());
        assert!(bg.deny(metered).is_none());
    }
}
