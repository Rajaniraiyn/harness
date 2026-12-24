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

use std::fmt;

use crate::http::{HeaderMap, Method};
use crate::url::Url;
use bytes::Bytes;

pub use crate::exchange::{
    BodyControl, COALESCE_MAX, Chunk, ChunkSender, Connection, HIGH_WATER, Head, HeadInfo,
    LOW_WATER, Pushed,
};
pub use crate::policy::{DEFAULT_CONNECT, EffectiveTimeouts, expected_len};
pub use crate::util::MAX_HEAD_FIELDS;
#[cfg(doc)]
use crate::{BodyStream, NetError};
use crate::{NetError as Error, Redirects};

/// A request after core preparation: every policy is an effective value.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Prepared {
    /// Request method.
    pub method: Method,
    /// Absolute `http(s)` URL without fragment.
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
}

/// An HTTP stack the [`crate::Client`] drives.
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

/// An `Arc<dyn Transport>` with a `Debug` (what [`crate::ClientOptions`] stores).
#[derive(Clone)]
pub(crate) struct Custom(pub(crate) std::sync::Arc<dyn Transport>);

impl fmt::Debug for Custom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transport(custom)")
    }
}
