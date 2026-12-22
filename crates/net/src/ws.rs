//! `WebSocket` messages, shared frame validation (pure), and the connection
//! API over a [`WsTransport`].

use std::time::Duration;

use bytes::Bytes;

use crate::codec::{Decode, Text};
use crate::error::NetError;
use crate::transport::WsTransport;

/// A `WebSocket` message. Text frames keep validated UTF-8 as [`Bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WsMessage {
    /// UTF-8 data frame.
    Text(Bytes),
    /// Binary data frame.
    Binary(Bytes),
    /// Ping control frame (the OS answers pings itself).
    Ping(Bytes),
    /// Pong control frame.
    Pong(Bytes),
    /// Close frame: `(code, reason)`, `None` = no status. Sent, `None`
    /// goes out as 1000 (normal closure).
    Close(Option<(u16, String)>),
}

impl WsMessage {
    /// Payload of data / ping / pong frames.
    pub fn payload(&self) -> Option<&Bytes> {
        match self {
            Self::Text(b) | Self::Binary(b) | Self::Ping(b) | Self::Pong(b) => Some(b),
            Self::Close(_) => None,
        }
    }

    /// A text frame.
    pub fn text(value: impl Into<Text>) -> Self {
        Self::Text(Bytes::from(value.into()))
    }

    /// A binary frame.
    pub fn binary(bytes: impl Into<Bytes>) -> Self {
        Self::Binary(bytes.into())
    }

    /// Decode a data frame with `codec`.
    ///
    /// # Errors
    /// Not a data frame, or the codec's decode error.
    pub fn decode<T, C: Decode<T>>(self, codec: C) -> Result<T, NetError> {
        codec.decode(self.into_data()?)
    }

    /// A data frame's payload as UTF-8 (no copy).
    ///
    /// # Errors
    /// Not a data frame, or invalid UTF-8.
    pub fn into_text(self) -> Result<Text, NetError> {
        Text::try_from(self.into_data()?)
    }

    fn into_data(self) -> Result<Bytes, NetError> {
        match self {
            Self::Text(b) | Self::Binary(b) => Ok(b),
            other => Err(NetError::Protocol(format!(
                "expected a websocket data frame, got {other:?}"
            ))),
        }
    }
}

/// How long a close waits for the peer's close frame (then
/// [`crate::TimeoutPhase::Total`]) on backends that see it.
#[cfg_attr(
    target_vendor = "apple",
    expect(dead_code, reason = "NSURLSession closes itself")
)]
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// RFC 6455 §7.4.1: message too big (sent when a message exceeds
/// `max_ws_message`).
#[cfg_attr(
    target_vendor = "apple",
    expect(dead_code, reason = "NSURLSession caps itself")
)]
pub(crate) const CLOSE_TOO_BIG: u16 = 1009;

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
pub fn parse_close(payload: &[u8]) -> Result<Option<(u16, String)>, NetError> {
    match payload {
        [] => Ok(None),
        [_] => Err(NetError::Protocol(
            "websocket close payload of one byte".into(),
        )),
        [a, b, reason @ ..] => close_status(u16::from_be_bytes([*a, *b]), reason).map(Some),
    }
}

/// A received message as delivered: text must be UTF-8 (RFC 6455 §8.1).
///
/// # Errors
/// [`NetError::Protocol`] for a text message that is not UTF-8.
pub fn validate_received(msg: WsMessage) -> Result<WsMessage, NetError> {
    match &msg {
        WsMessage::Text(b) if std::str::from_utf8(b).is_err() => Err(NetError::Protocol(
            "websocket text message is not UTF-8".into(),
        )),
        _ => Ok(msg),
    }
}

/// RFC 6455 §7.4 / §5.5: what a client may send.
///
/// # Errors
/// [`NetError::Invalid`].
pub(crate) fn check_close(code: u16, reason: &str) -> Result<(), NetError> {
    if !valid_close_code(code) {
        return Err(NetError::Invalid(format!("websocket close code {code}")));
    }
    if reason.len() > MAX_CLOSE_REASON {
        return Err(NetError::Invalid(
            "websocket close reason over 123 bytes".into(),
        ));
    }
    Ok(())
}

/// A `WebSocket` from [`crate::Client::connect_ws`]. Dropping it closes the
/// socket.
#[derive(Debug)]
pub struct WsConnection {
    inner: Box<dyn WsTransport>,
}

impl WsConnection {
    pub(crate) fn new(inner: Box<dyn WsTransport>) -> Self {
        Self { inner }
    }

    /// Send a frame; [`WsMessage::Close`] performs [`Self::close`] (`None`
    /// = 1000, no reason).
    ///
    /// Resolves once the OS stack took the frame; a later transport failure
    /// surfaces on a later `send` / `recv`.
    ///
    /// # Errors
    /// Socket closed / failed, a text frame that is not UTF-8
    /// ([`NetError::Invalid`]), or a control frame the OS sends itself
    /// ([`NetError::Unsupported`] on `WinHTTP` / Apple).
    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        match message {
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                self.close(code, &reason).await
            }
            WsMessage::Text(ref b) if std::str::from_utf8(b).is_err() => Err(NetError::Invalid(
                "websocket text frame is not UTF-8".into(),
            )),
            message => self.inner.send(message).await,
        }
    }

    /// The next message. After a [`WsMessage::Close`] further calls fail.
    ///
    /// # Errors
    /// Socket closed or failed, or a peer protocol violation.
    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        self.inner.recv().await
    }

    /// Close with `code` (sendable per RFC 6455) and `reason` (≤ 123
    /// bytes), waiting for the peer's close where the OS lets us (10 s,
    /// then [`crate::TimeoutPhase::Total`]).
    ///
    /// # Errors
    /// [`NetError::Invalid`] for an unsendable code or long reason; socket
    /// failure; timeout.
    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        check_close(code, reason)?;
        self.inner.close(code, reason).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_codes() {
        assert!(check_close(1000, "bye").is_ok());
        assert!(check_close(4000, "").is_ok());
        for bad in [0, 999, 1004, 1005, 1006, 1015, 2999, 5000] {
            assert!(check_close(bad, "").is_err(), "{bad}");
        }
        assert!(check_close(1000, &"x".repeat(124)).is_err());
    }

    #[test]
    fn peer_close_and_data() {
        assert_eq!(parse_close(&[]), Ok(None));
        assert_eq!(
            parse_close(&[0x03, 0xe8, b'o', b'k']),
            Ok(Some((1000, "ok".into())))
        );
        assert!(parse_close(&[0x03]).is_err());
        assert!(parse_close(&[0x03, 0xed]).is_err(), "1005 is never sent");
        assert!(parse_close(&[0x03, 0xe8, 0xff]).is_err());
        let mut long = vec![0x03, 0xe8];
        long.extend([b'x'; 124]);
        assert!(parse_close(&long).is_err(), "past a control frame");
        assert!(parse_close(&long[..125]).is_ok());
        let bad = Bytes::from_static(b"\xff");
        assert!(validate_received(WsMessage::Text(bad.clone())).is_err());
        assert_eq!(
            validate_received(WsMessage::Binary(bad.clone())),
            Ok(WsMessage::Binary(bad))
        );
    }

    #[test]
    fn data_frames_only() {
        assert_eq!(&*WsMessage::text("hi").into_text().unwrap(), "hi");
        assert!(WsMessage::Ping(Bytes::new()).into_text().is_err());
        assert!(WsMessage::Close(None).payload().is_none());
    }
}
