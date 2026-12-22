//! The backend contract: what a transport (an OS stack, or the
//! simulator's scripted servers) receives and how it answers.
//!
//! # Roles
//!
//! The core ([`crate::Client`]) resolves every policy into a [`Prepared`]
//! request, creates the exchange ([`BodyStream::channel`]), arms the total
//! deadline, and calls [`Transport::start`] with the request and the
//! producer half ([`ChunkSender`]). The transport performs the exchange and
//! answers through the sender; the consumer reads the head and the body
//! from the other half on any executor.
//!
//! # Who calls what, where
//!
//! | Call | Caller | Thread |
//! |---|---|---|
//! | [`Transport::start`] | core, inside `Client::send` | the caller's executor; must return promptly (hand off, never block on I/O) |
//! | [`ChunkSender`] methods | transport | any (its callback thread, a reactor, a sim task) |
//! | [`BodyControl::set_paused`] | core | the thread that pushed (pause) or polled (resume) |
//! | [`BodyControl::cancel`] | core | the consumer's thread (drop), or the `rt` timer (total deadline) |
//! | [`Transport::connect_ws`] | core, inside `Client::connect_ws` | the caller's executor; the future is polled there |
//! | [`WsTransport`] methods | the [`crate::WsConnection`] owner | the caller's executor |
//!
//! # Ordering and terminal states (HTTP)
//!
//! 1. `start` returns `Err` only when nothing started (no sender call
//!    follows; the sender is dropped). `Ok` hands the exchange off.
//! 2. Optional [`ChunkSender::set_control`], once, before any data.
//! 3. Exactly one final head: [`ChunkSender::respond_with`]. Interim (1xx)
//!    heads and redirects the transport follows are its own business; a
//!    followed redirect reports the effective URL in [`HeadInfo::url`].
//! 4. Any number of [`ChunkSender::push`]es; honour [`Pushed::Paused`] /
//!    [`BodyControl::set_paused`] (backpressure: [`HIGH_WATER`] buffered
//!    bytes pause, [`LOW_WATER`] resume) and stop on [`Pushed::Closed`].
//! 5. Exactly one terminal call: [`ChunkSender::close`] (a remaining
//!    `Content-Length` must match, else the consumer sees
//!    [`NetError::Protocol`]) or [`ChunkSender::fail`] (also fails a head
//!    not yet delivered). Dropping every sender clone without one fails
//!    the exchange with [`NetError::Io`].
//!
//! Terminal states, each final: clean close, failure, consumer cancel
//! (drop / frame error → `cancel()` once), total deadline (`Timeout{Total}`
//! after the queued bytes, then `cancel()` once). `cancel()` never follows
//! a close or fail. At the terminal transition the core drops the
//! control, which breaks `control → sender → control` cycles.
//!
//! The core does not follow redirects: a transport either follows them
//! natively (reporting [`HeadInfo::url`]) or delivers the 3xx. Transports
//! that decide per hop use the same policy as the platform backends.
//!
//! # `WebSockets`
//!
//! [`Transport::connect_ws`] resolves once the upgrade completed (bounded
//! by the core with `timeouts.total`; the transport bounds the handshake
//! with `timeouts.connect`). The [`WsTransport`] it returns closes the
//! socket when dropped. The core validates outgoing close codes, UTF-8 of
//! outgoing text, and routes `Close` messages to [`WsTransport::close`];
//! the transport validates what it receives ([`validate_received`],
//! [`parse_close`]) and fails with [`NetError::BodyLimit`] (closing with
//! 1009) for a message over [`Prepared::max_ws_message`].

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::http::{HeaderMap, Method};
use crate::url::Url;
use bytes::Bytes;

#[cfg(feature = "ws")]
use crate::WsMessage;
pub use crate::exchange::{
    BodyControl, COALESCE_MAX, Chunk, ChunkSender, Connection, HIGH_WATER, Head, HeadInfo,
    LOW_WATER, Pushed,
};
pub use crate::policy::{DEFAULT_CONNECT, EffectiveTimeouts, expected_len};
pub use crate::util::MAX_HEAD_FIELDS;
#[cfg(feature = "ws")]
pub use crate::ws::{parse_close, validate_received};
#[cfg(doc)]
use crate::{BodyStream, NetError};
use crate::{NetError as Error, Redirects};

/// A boxed, sendable future (the same shape as `os::BoxFuture`).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A request after core preparation: every policy is an effective value.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Prepared {
    /// Request method.
    pub method: Method,
    /// Absolute URL without fragment: `http(s)` for [`Transport::start`],
    /// `ws(s)` for [`Transport::connect_ws`].
    pub url: Url,
    /// Caller headers merged with the client defaults (`User-Agent`
    /// included; transports add no agent string).
    pub headers: HeaderMap,
    /// A non-empty body, only for methods that carry one.
    pub body: Option<Bytes>,
    /// Redirect policy for transports that follow redirects.
    pub redirects: Redirects,
    /// Deadlines (`total` is the core's; `connect` / `idle` are native).
    pub timeouts: EffectiveTimeouts,
    /// Use the client's cookie jar.
    pub use_cookies: bool,
    /// Ask for compressed content and decode it (the caller set no
    /// `Accept-Encoding`). Apple decodes regardless.
    pub decompress: bool,
    /// Attempt HTTP/3 for this origin.
    pub h3: bool,
    /// Largest `WebSocket` message to assemble.
    pub max_ws_message: u64,
}

/// An HTTP / `WebSocket` stack the [`crate::Client`] drives.
///
/// The platform backends implement it; [`crate::ClientOptions::transport`]
/// installs another one (the simulator's scripted servers). See the module
/// docs for the full contract.
pub trait Transport: Send + Sync + 'static {
    /// Hand off one exchange and return. The transport answers through
    /// `tx` from any thread.
    ///
    /// # Errors
    /// Nothing was started (invalid for this stack, unsupported, the stack
    /// failed to start); no `tx` call follows.
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), Error>;

    /// Open a `WebSocket`; resolves after the upgrade. Default:
    /// [`NetError::Unsupported`].
    #[cfg(feature = "ws")]
    fn connect_ws(&self, req: Prepared) -> BoxFuture<'static, Result<Box<dyn WsTransport>, Error>> {
        drop(req);
        Box::pin(std::future::ready(Err(Error::Unsupported(
            "WebSockets on this transport",
        ))))
    }

    /// `true` when the stack keeps no shared Alt-Svc store of its own: the
    /// core then learns HTTP/3 support from responses and sets
    /// [`Prepared::h3`] from it (`WinHTTP`, curl). Default `false`.
    fn learns_alt_svc(&self) -> bool {
        false
    }

    /// Load what the first request would load ([`crate::Client::warm_up`];
    /// runs on `rt`'s blocking lane). Default: nothing.
    fn warm_up(&self) {}
}

/// One open `WebSocket`. Dropping it closes the socket.
#[cfg(feature = "ws")]
pub trait WsTransport: Send + Sync + fmt::Debug {
    /// Send a data or ping / pong frame (never `Close`: the core routes it
    /// to [`Self::close`]); resolves once the stack took it.
    fn send(&self, m: WsMessage) -> BoxFuture<'_, Result<(), Error>>;

    /// The next message; after a `Close`, [`NetError::Protocol`]
    /// (`websocket is closed`).
    fn recv(&self) -> BoxFuture<'_, Result<WsMessage, Error>>;

    /// Send a close frame (`code` / `reason` validated by the core) and
    /// wait for the peer's where the stack allows.
    fn close(&self, code: u16, reason: &str) -> BoxFuture<'_, Result<(), Error>>;
}

/// An `Arc<dyn Transport>` with a `Debug` (what [`crate::ClientOptions`] stores).
#[derive(Clone)]
pub(crate) struct Custom(pub(crate) std::sync::Arc<dyn Transport>);

impl fmt::Debug for Custom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transport(custom)")
    }
}
