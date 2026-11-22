//! Client configuration: one struct whose native knobs map one to one, with no emulation.

use std::{borrow::Cow, num::NonZeroU64};

use crate::Url;

/// Settings of a [`Client`](crate::Client). Each field names the OS knob it maps to.
#[derive(Clone, Debug)]
#[non_exhaustive]
#[cfg_attr(
    all(target_vendor = "apple", any(test, net_test_tls)),
    expect(
        clippy::struct_excessive_bools,
        reason = "the native knobs map 1:1, plus the test-only TLS bypass"
    )
)]
pub struct Config {
    /// The `User-Agent` sent unless a request sets its own. Default `libharness/<version>`.
    ///
    /// WinHTTP: the agent string of `WinHttpOpen`. URLSession: the `User-Agent` additional
    /// header. libcurl: `CURLOPT_USERAGENT`. HttpEngine: `setUserAgent`.
    pub user_agent: Cow<'static, str>,
    /// Most redirect hops the client follows; `0` returns the 3xx itself. Default 10.
    ///
    /// Always the client's own loop: every native automatic redirect is switched off
    /// (`WINHTTP_OPTION_REDIRECT_POLICY_NEVER`, `CURLOPT_FOLLOWLOCATION` off, a
    /// URLSession delegate that refuses, HttpEngine `setFollowRedirects(false)`).
    pub redirects: u8,
    /// Where connections go through. Default [`Proxy::System`].
    pub proxy: Proxy,
    /// Priority of this client's work.
    ///
    /// Windows: the threadpool callback priority. Apple: the dispatch queue QoS class. Linux
    /// and Android: the thread and socket priority. Default [`rt::Qos::Default`].
    pub qos: rt::Qos,
    /// Longest response body in bytes the client delivers before failing with
    /// [`Kind::BodyLimit`](crate::Kind::BodyLimit); `None` for no limit. Default `None`.
    pub max_body: Option<NonZeroU64>,
    /// When the OS may send the user's Windows credentials unasked. Default
    /// [`Autologon::Intranet`].
    ///
    /// `WINHTTP_OPTION_AUTOLOGON_POLICY` (`Never` / `Intranet` = `MEDIUM` / `Always` = `LOW`).
    #[cfg(windows)]
    pub autologon: Autologon,
    /// Whether expensive interfaces (cellular, hotspot) may be used. Default `true`.
    ///
    /// `NSURLSessionConfiguration.allowsExpensiveNetworkAccess`.
    #[cfg(target_vendor = "apple")]
    pub allows_expensive: bool,
    /// Whether Low Data Mode networks may be used. Default `true`.
    ///
    /// `NSURLSessionConfiguration.allowsConstrainedNetworkAccess`.
    #[cfg(target_vendor = "apple")]
    pub allows_constrained: bool,
    /// Whether a request waits for connectivity instead of failing at once. Default `false`.
    ///
    /// `NSURLSessionConfiguration.waitsForConnectivity`.
    #[cfg(target_vendor = "apple")]
    pub waits_for_connectivity: bool,
    /// The `TrafficStats` tag of the client's sockets, when set. Default `None`.
    ///
    /// HttpEngine: `setTrafficStatsTag`.
    #[cfg(target_os = "android")]
    pub traffic_tag: Option<u32>,
    /// Accepts any server certificate. Exists only in test builds; never in a shipping build.
    ///
    /// WinHTTP: `SECURITY_FLAG_IGNORE_*`. libcurl: `CURLOPT_SSL_VERIFYPEER` / `VERIFYHOST` off.
    /// URLSession: a delegate trusting the server trust. Default `false`.
    #[cfg(any(test, net_test_tls))]
    pub insecure_tls: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            user_agent: Cow::Borrowed(concat!("libharness/", env!("CARGO_PKG_VERSION"))),
            redirects: 10,
            proxy: Proxy::System,
            qos: rt::Qos::Default,
            max_body: None,
            #[cfg(windows)]
            autologon: Autologon::Intranet,
            #[cfg(target_vendor = "apple")]
            allows_expensive: true,
            #[cfg(target_vendor = "apple")]
            allows_constrained: true,
            #[cfg(target_vendor = "apple")]
            waits_for_connectivity: false,
            #[cfg(target_os = "android")]
            traffic_tag: None,
            #[cfg(any(test, net_test_tls))]
            insecure_tls: false,
        }
    }
}

/// Where a client's connections go through.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum Proxy {
    /// The operating system's proxy settings (WinHTTP automatic proxy and PAC, the system
    /// configuration on Apple, the proxy environment for libcurl).
    #[default]
    System,
    /// A direct connection, whatever the system says.
    None,
    /// This proxy for every request.
    Url(Url),
}

/// When Windows may send the signed-in user's credentials without being asked.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub enum Autologon {
    /// Never.
    Never,
    /// Only to servers in the intranet zone.
    #[default]
    Intranet,
    /// To every server that asks.
    Always,
}
