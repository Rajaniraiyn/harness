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

/// What the connection a request failed on had done before it failed.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Connection {
    /// Dialed for this request.
    Fresh,
    /// Taken from the pool of idle keep-alive connections; no response byte has arrived.
    Reused,
    /// Some of the response arrived.
    Answered,
}

/// Whether a failed request's body can be sent again.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Replay {
    /// Empty or in memory: a copy exists.
    Possible,
    /// A streamed body that was polled is gone.
    Gone,
}

#[cfg(windows)]
impl From<bool> for Replay {
    /// `Possible` when the body is replayable.
    fn from(replayable: bool) -> Self {
        if replayable {
            Self::Possible
        } else {
            Self::Gone
        }
    }
}

/// Whether a request that failed goes out again on a fresh connection, for every method: the
/// browser rule (Chromium's `HttpNetworkTransaction::ShouldResendRequest`, RFC 9110 §9.2.2).
///
/// A server closes an idle keep-alive connection while the next request is on its way, and
/// that request never reached its processing: when it travelled on a [`Connection::Reused`]
/// one and the connection failed before any response byte, it is sent again, if its body can
/// be [`Replay`]ed (empty or in memory; a streamed body that was polled is gone).
/// Never after response bytes (the server acted), on a fresh connection (the failure is real),
/// or after a timeout (the client's, not the connection's). The trade-off browsers accept
/// too: a server that read the whole request and dropped the connection without a byte of
/// answer gets it again.
///
/// libcurl applies the same rule inside `curl_multi` (`Curl_retry_request`); the curl
/// transport only makes its body replayable.
///
/// Backend limit, measured on curl (Linux) and WinHTTP: a reused connection that closes
/// inside the status line (`HTTP/1.` and the end) counts as "no response byte" for both, and
/// the request is sent again; the origin reads the POST twice. Neither backend reports the
/// partial bytes, so this cannot be told apart from a connection closed before any.
#[cfg(windows)]
pub(crate) const fn resend(connection: Connection, body: Replay) -> bool {
    matches!((connection, body), (Connection::Reused, Replay::Possible))
}

#[cfg(all(test, windows))]
mod tests {
    use super::{
        Connection,
        Replay::{Gone, Possible},
        resend,
    };

    /// The rule is the same for every method: it takes none.
    #[test]
    fn resend_only_a_replayable_request_lost_on_a_reused_connection() {
        assert!(resend(Connection::Reused, Possible));
        assert!(!resend(Connection::Reused, Gone), "a streamed body is gone");
        assert!(!resend(Connection::Fresh, Possible), "a real failure");
        assert!(!resend(Connection::Answered, Possible), "the server acted");
        assert!(!resend(Connection::Fresh, Gone) && !resend(Connection::Answered, Gone));
    }
}
