//! The one HTTP plug point.

use crate::{BoxFuture, Error, Kind, Request, Response, ws};

/// One HTTP hop over some stack: the OS's, a test double, a recorder or a tunnel.
///
/// The contract, which the [`Client`](crate::Client) relies on:
///
/// - **One hop.** `send` performs exactly the request it is given and never follows
///   redirects: a 3xx is a normal [`Response`].
/// - **No timeouts.** A transport applies none; the client races the returned future against
///   the head limit and guards the body's idleness. Dropping the future cancels the transfer.
/// - **The final head, once.** The future resolves with the final response head (interim 1xx
///   responses are not surfaced) or with an error.
/// - **Body invariants.** The response [`Body`](crate::Body) never yields empty chunks and
///   is fused; `None` is a clean end; a body shorter or longer than its declared length, or a
///   lost connection, is one `Some(Err(Protocol))` before `None`.
/// - **Cancel on drop.** Dropping the response body (or the request future) cancels the
///   transfer synchronously, without waiting.
pub trait Transport: Send + Sync + 'static {
    /// Sends one request and resolves with the response head and its streaming body.
    ///
    /// # Errors
    ///
    /// Any failure to deliver a response head: DNS, connect, TLS, protocol or I/O errors.
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>>;

    /// Opens a WebSocket by upgrading `request`; the default reports [`Kind::Unsupported`].
    ///
    /// # Errors
    ///
    /// The upgrade failed, or the transport has no WebSocket support.
    fn websocket(&self, request: Request) -> BoxFuture<'static, Result<ws::WebSocket, Error>> {
        drop(request);
        Box::pin(async { Err(Error::new(Kind::Unsupported, "websocket")) })
    }
}
