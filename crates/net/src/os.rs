//! OS-specific knobs — one pattern for every backend (mirrors `rt::Builder::platform`).
//!
//! Each target has a module with a `ClientOptions` and a `RequestOptions`
//! struct; only the current target's module is compiled. Apply them with
//! [`crate::ClientBuilder::platform`] and [`crate::RequestOptions::platform`]:
//!
//! ```ignore
//! let client = net::Client::builder()
//!     .platform(|p| p.waits_for_connectivity(true)) // Apple-only setter
//!     .build()?;
//! ```
//!
//! Gate such calls with the same `cfg` as the module you use
//! (`net::os::apple`, `net::os::windows`, `net::os::linux`, `net::os::android`).
//! [`PlatformClientOptions`] / [`PlatformRequestOptions`] alias the current
//! target's types.

macro_rules! setters {
    ($ty:ident { $($(#[$m:meta])* $field:ident : $t:ty),* $(,)? }) => {
        impl $ty {
            $(
                $(#[$m])*
                #[inline]
                #[must_use]
                pub fn $field(mut self, v: $t) -> Self {
                    self.$field = v;
                    self
                }
            )*
        }
    };
}

/// Apple (`NSURLSession`) knobs.
#[cfg(target_vendor = "apple")]
pub mod apple {
    /// Session-level (`NSURLSessionConfiguration`).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct ClientOptions {
        pub http_maximum_connections_per_host: usize,
        pub waits_for_connectivity: bool,
        pub allows_expensive_network_access: bool,
    }

    impl Default for ClientOptions {
        fn default() -> Self {
            Self {
                http_maximum_connections_per_host: 6,
                waits_for_connectivity: false,
                allows_expensive_network_access: true,
            }
        }
    }

    setters!(ClientOptions {
        http_maximum_connections_per_host: usize,
        waits_for_connectivity: bool,
        allows_expensive_network_access: bool,
    });

    /// Per-request (`NSURLRequest`).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct RequestOptions {
        pub allows_cellular: bool,
        pub allows_constrained_network: bool,
        pub allows_expensive_network: bool,
    }

    impl Default for RequestOptions {
        fn default() -> Self {
            Self {
                allows_cellular: true,
                allows_constrained_network: true,
                allows_expensive_network: true,
            }
        }
    }

    setters!(RequestOptions {
        allows_cellular: bool,
        allows_constrained_network: bool,
        allows_expensive_network: bool,
    });
}

/// Windows (WinHTTP) knobs.
#[cfg(windows)]
pub mod windows {
    /// `WINHTTP_OPTION_AUTOLOGON_POLICY`.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum WinAutologon {
        #[default]
        SecurityLevelMedium = 0,
        Never = 1,
        Always = 2,
    }

    /// Session-level.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct ClientOptions {
        pub enable_http2: bool,
        pub automatic_decompression: bool,
        pub autologon_policy: WinAutologon,
    }

    impl Default for ClientOptions {
        fn default() -> Self {
            Self {
                enable_http2: true,
                automatic_decompression: true,
                autologon_policy: WinAutologon::default(),
            }
        }
    }

    setters!(ClientOptions {
        enable_http2: bool,
        automatic_decompression: bool,
        autologon_policy: WinAutologon,
    });

    /// Per-request (none yet).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct RequestOptions {}
}

/// Linux (libcurl) knobs.
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub mod linux {
    /// Session-level (curl multi / easy defaults).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct ClientOptions {
        /// `CURLOPT_TCP_KEEPALIVE`.
        pub tcp_keepalive: bool,
        /// `CURLMOPT_MAXCONNECTS` (idle connection cache size).
        pub max_connects: Option<u32>,
    }

    impl Default for ClientOptions {
        fn default() -> Self {
            Self {
                tcp_keepalive: true,
                max_connects: None,
            }
        }
    }

    setters!(ClientOptions {
        tcp_keepalive: bool,
        max_connects: Option<u32>,
    });

    /// Per-request.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct RequestOptions {
        /// `CURLOPT_FORBID_REUSE` — close the connection after this request.
        pub forbid_reuse: bool,
    }

    setters!(RequestOptions { forbid_reuse: bool });
}

/// Android (HttpEngine / `HttpURLConnection`) knobs.
#[cfg(target_os = "android")]
pub mod android {
    /// Session-level.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct ClientOptions {
        /// `TrafficStats.setThreadStatsTag` for transfers of this client.
        pub traffic_stats_tag: Option<i32>,
    }

    setters!(ClientOptions {
        traffic_stats_tag: Option<i32>,
    });

    /// Per-request (none yet).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct RequestOptions {}
}

#[cfg(target_os = "android")]
pub use android::{
    ClientOptions as PlatformClientOptions, RequestOptions as PlatformRequestOptions,
};
#[cfg(target_vendor = "apple")]
pub use apple::{ClientOptions as PlatformClientOptions, RequestOptions as PlatformRequestOptions};
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub use linux::{ClientOptions as PlatformClientOptions, RequestOptions as PlatformRequestOptions};
#[cfg(windows)]
pub use windows::{
    ClientOptions as PlatformClientOptions, RequestOptions as PlatformRequestOptions,
};
