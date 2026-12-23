//! Client and request options, the same on every target. [`ClientOptions`]
//! doubles as the builder.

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
pub struct ClientOptions {
    pub(crate) base_url: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) default_headers: DefaultHeaders,
    pub(crate) proxy: ProxyOptions,
    pub(crate) use_cookies: bool,
    pub(crate) redirects: Redirects,
    pub(crate) timeouts: Timeouts,
    pub(crate) alt_svc_dir: Option<PathBuf>,
    pub(crate) max_ws_message: u64,
    pub(crate) transport: Option<Custom>,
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
            alt_svc_dir: None,
            max_ws_message: 16 << 20,
            transport: None,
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

    /// Persist learned HTTP/3 support in this directory (an absolute path;
    /// any other is ignored). Windows / Linux only; read in the background at client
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
    /// [`crate::NetError::Invalid`] for a bad header or base URL, or an
    /// option the platform's stack cannot honour.
    pub fn build(self) -> Result<crate::Client, crate::NetError> {
        crate::Client::with_options(self)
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
    /// Largest `WebSocket` message `recv` assembles (default 16 MiB); a
    /// bigger one fails the socket with [`crate::NetError::BodyLimit`]
    /// (close 1009) before the buffer grows past it.
    max_ws_message: u64,
});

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
}
