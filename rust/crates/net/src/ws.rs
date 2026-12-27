//! `WebSocket` messages, what is checked of them (pure), and the connection
//! API over a [`WsTransport`].

use std::collections::VecDeque;
use std::future::{Future as _, poll_fn};
use std::pin::Pin;
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;

use bytes::Bytes;

use crate::error::{NetError, TimeoutPhase};
use crate::transport::WsTransport;

/// A `WebSocket` message that arrived. (The OS answers pings itself.)
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WsMessage {
    /// Text (valid UTF-8).
    Text(Bytes),
    /// Binary data.
    Binary(Bytes),
    /// The peer closes: `(code, reason)`, `None` = no status. The last one.
    Close(Option<(u16, String)>),
}

/// A close reason's room in a control frame (125 bytes, less the code).
pub(crate) const MAX_CLOSE_REASON: usize = 123;

/// RFC 6455 §7.4: a close code an endpoint may put on the wire.
pub(crate) const fn valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// The error of every operation after the close handshake.
pub(crate) fn closed() -> NetError {
    NetError::Protocol("websocket is closed".into())
}

/// A peer's close status, strictly: a code a peer must not send, a reason
/// over 123 bytes or a non-UTF-8 reason fails the connection.
///
/// # Errors
/// [`NetError::Protocol`].
pub(crate) fn close_status(code: u16, reason: &[u8]) -> Result<(u16, String), NetError> {
    if !valid_close_code(code) {
        return Err(NetError::Protocol(format!(
            "invalid websocket close code {code}"
        )));
    }
    if reason.len() > MAX_CLOSE_REASON {
        return Err(NetError::Protocol(
            "websocket close reason over 123 bytes".into(),
        ));
    }
    let reason = std::str::from_utf8(reason)
        .map_err(|_| NetError::Protocol("websocket close reason is not UTF-8".into()))?;
    Ok((code, reason.to_owned()))
}

/// A close frame's payload → [`WsMessage::Close`] content.
///
/// # Errors
/// A one-byte payload, or an invalid code / reason.
#[cfg(any(target_os = "linux", test, kani))]
pub(crate) fn parse_close(payload: &[u8]) -> Result<Option<(u16, String)>, NetError> {
    match payload {
        [] => Ok(None),
        [_] => Err(NetError::Protocol(
            "websocket close payload of one byte".into(),
        )),
        [a, b, reason @ ..] => close_status(u16::from_be_bytes([*a, *b]), reason).map(Some),
    }
}

/// What a socket received until its owner takes it, and how it ended. A
/// backend reads while [`wants`](Self::wants) says so.
#[derive(Default)]
#[cfg_attr(
    target_vendor = "apple",
    expect(dead_code, reason = "NSURLSession has its own")
)]
pub(crate) struct Inbox {
    ready: VecDeque<WsMessage>,
    /// Nothing follows the ready ones.
    end: Option<NetError>,
    waker: Option<Waker>,
}

#[cfg_attr(
    target_vendor = "apple",
    expect(dead_code, reason = "NSURLSession has its own")
)]
impl Inbox {
    /// Somebody waits for a message (until there is one).
    pub(crate) fn wants(&self) -> bool {
        self.waker.is_some()
    }

    /// How it ended, if it did.
    pub(crate) fn check(&self) -> Result<(), NetError> {
        self.end.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn poll(&mut self, cx: &Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        if let Some(message) = self.ready.pop_front() {
            return Poll::Ready(Ok(message));
        }
        self.check()?;
        self.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// A message arrived. Whom to wake, outside of any lock.
    #[must_use]
    pub(crate) fn push(&mut self, message: WsMessage) -> Option<Waker> {
        if let WsMessage::Text(text) = &message
            && std::str::from_utf8(text).is_err()
        {
            let why = "websocket text message is not UTF-8";
            return self.end(NetError::Protocol(why.into()));
        }
        if matches!(message, WsMessage::Close(_)) {
            self.end.get_or_insert_with(closed);
        }
        self.ready.push_back(message);
        self.waker.take()
    }

    /// Nothing more will arrive. Whom to wake, outside of any lock.
    #[must_use]
    pub(crate) fn end(&mut self, why: NetError) -> Option<Waker> {
        self.end.get_or_insert(why);
        self.waker.take()
    }
}

/// A `WebSocket` from [`crate::Client::connect_ws`]. Dropping it closes the
/// socket.
#[derive(Debug)]
pub struct WsConnection {
    inner: Box<dyn WsTransport>,
    /// The longest to wait for a message,
    idle: Option<Duration>,
    /// after the last one, or what was sent since.
    since: rt::Instant,
    quiet: Option<rt::Sleep>,
}

impl WsConnection {
    pub(crate) fn new(inner: Box<dyn WsTransport>, idle: Option<Duration>) -> Self {
        Self {
            inner,
            idle,
            since: rt::now(),
            quiet: None,
        }
    }

    /// Send a text message. It is on its way when this returns; that it
    /// cannot get there shows where the next one is received.
    ///
    /// # Errors
    /// The socket is closed or failed.
    pub fn send(&mut self, text: impl Into<Bytes>) -> Result<(), NetError> {
        self.since = rt::now();
        self.inner.send(text.into())
    }

    /// The next message. After a [`WsMessage::Close`] further calls fail.
    ///
    /// # Errors
    /// The socket is closed or failed, the peer broke the protocol, or it was
    /// silent for [`crate::ClientOptions::idle_timeout`].
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        if let Poll::Ready(message) = self.inner.poll_recv(cx) {
            self.since = rt::now();
            return Poll::Ready(message);
        }
        let Some(idle) = self.idle else {
            return Poll::Pending;
        };
        // One timer for many messages: it is put off only when it fires.
        let at = self.since + idle;
        let quiet = self.quiet.get_or_insert_with(|| rt::sleep_until(at));
        loop {
            ready!(Pin::new(&mut *quiet).poll(cx));
            if quiet.deadline() >= at {
                return Poll::Ready(Err(NetError::timeout(TimeoutPhase::Idle)));
            }
            quiet.reset(at);
        }
    }

    /// See [`poll_recv`](Self::poll_recv). Giving up loses no message.
    ///
    /// # Errors
    /// As there.
    pub async fn recv(&mut self) -> Result<WsMessage, NetError> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Nobody waits for a message now, and none should come. Whether that is
    /// so: `false` if the socket ended, or is out of step. (It is told so of
    /// an end in the meantime when asked again.)
    pub fn rest(&mut self) -> bool {
        self.quiet = None;
        let mut nobody = Context::from_waker(Waker::noop());
        self.inner.poll_recv(&mut nobody).is_pending()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_close() {
        assert_eq!(parse_close(&[]), Ok(None));
        assert_eq!(
            parse_close(&[0x03, 0xe8, b'o', b'k']),
            Ok(Some((1000, "ok".into())))
        );
        assert!(parse_close(&[0x03]).is_err());
        assert!(parse_close(&[0x03, 0xed]).is_err(), "1005 is never sent");
        assert!(parse_close(&[0x03, 0xe8, 0xff]).is_err());
        for bad in [0, 999, 1004, 1005, 1006, 1015, 2999, 5000] {
            assert!(close_status(bad, b"").is_err(), "{bad}");
        }
        let mut long = vec![0x03, 0xe8];
        long.extend([b'x'; 124]);
        assert!(parse_close(&long).is_err(), "past a control frame");
        assert!(parse_close(&long[..125]).is_ok());
    }

    #[cfg(not(target_vendor = "apple"))]
    #[test]
    fn an_inbox_ends_after_what_is_in_it() {
        let cx = Context::from_waker(Waker::noop());
        let text = |t: &'static [u8]| WsMessage::Text(Bytes::from_static(t));
        let mut inbox = Inbox::default();
        assert!(!inbox.wants(), "nobody asked");
        assert!(inbox.poll(&cx).is_pending() && inbox.wants());
        assert!(inbox.push(text(b"a")).is_some() && !inbox.wants());
        assert!(inbox.push(WsMessage::Close(None)).is_none());
        assert!(inbox.end(NetError::Cancelled).is_none() && inbox.check().is_err());
        assert_eq!(inbox.poll(&cx), Poll::Ready(Ok(text(b"a"))));
        assert_eq!(inbox.poll(&cx), Poll::Ready(Ok(WsMessage::Close(None))));
        assert_eq!(inbox.poll(&cx), Poll::Ready(Err(closed())), "the first");

        let mut inbox = Inbox::default();
        let _ = inbox.push(text(b"\xff"));
        assert!(matches!(
            inbox.poll(&cx),
            Poll::Ready(Err(NetError::Protocol(_)))
        ));
    }
}
