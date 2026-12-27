//! What a [`crate::Client`] can be told, the same on every target.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::transport::{Custom, Transport};

/// The options of a [`crate::Client`], and its builder
/// ([`crate::Client::builder`] … [`Self::build`]). What is not here is the
/// same for every request: the system's proxy, its cookie jar, ten redirects
/// at most, a minute to connect.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {
    pub(crate) user_agent: Option<String>,
    pub(crate) idle: Option<Duration>,
    pub(crate) alt_svc_dir: Option<PathBuf>,
    pub(crate) max_ws_message: Option<u64>,
    pub(crate) transport: Option<Custom>,
}

/// [`ClientOptions::max_ws_message`] unless set.
pub(crate) const MAX_WS_MESSAGE: u64 = 16 << 20;

impl ClientOptions {
    /// Persist learned HTTP/3 support in this directory (an absolute path;
    /// any other is ignored). Windows / Linux only; read in the background at client
    /// creation, written in the background when the last clone drops.
    #[must_use]
    pub fn alt_svc_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.alt_svc_dir = Some(dir.into());
        self
    }

    /// `User-Agent` (none is sent otherwise); a request header overrides it.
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

    /// The longest a request may go without progress, and the longest to wait
    /// for a `WebSocket`'s next message (no limit otherwise).
    #[must_use]
    pub fn idle_timeout(mut self, v: Duration) -> Self {
        self.idle = Some(v);
        self
    }

    /// Largest `WebSocket` message `recv` assembles (default 16 MiB); a
    /// bigger one fails the socket with [`crate::NetError::BodyLimit`] before
    /// the buffer grows past it.
    #[must_use]
    pub fn max_ws_message(mut self, bytes: u64) -> Self {
        self.max_ws_message = Some(bytes);
        self
    }

    /// Create the client.
    ///
    /// # Errors
    /// [`crate::NetError::Invalid`] for a bad `User-Agent`.
    pub fn build(self) -> Result<crate::Client, crate::NetError> {
        crate::Client::with_options(self)
    }
}
