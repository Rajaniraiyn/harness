use std::future::poll_fn;
use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;
use http::{HeaderMap, StatusCode, Version};
use serde::de::DeserializeOwned;

use crate::codec::{Format, FromBody, Text};
use crate::error::NetError;
use crate::reactor::BodyStream;
use crate::sse::SseStream;

/// Final response head delivered by a backend.
#[derive(Debug)]
pub(crate) struct Head {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub version: Option<Version>,
}

impl Head {
    /// Validate a raw status code.
    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "WinHTTP builds its head from typed queries")
    )]
    pub(crate) fn new(
        status: u16,
        headers: HeaderMap,
        version: Option<Version>,
    ) -> Result<Self, NetError> {
        Ok(Self {
            status: crate::policy::status(status)?,
            headers,
            version,
        })
    }
}

/// Response head plus a streaming body.
#[derive(Debug)]
pub struct Response {
    /// Final status (after followed redirects).
    pub status: StatusCode,
    /// Final headers.
    pub headers: HeaderMap,
    /// Streaming body; dropping it early cancels the transfer.
    pub body: BodyStream,
}

impl Response {
    /// Protocol actually used, when the stack reports it: with the head on
    /// most backends; Apple reports it only once the body ended (task
    /// metrics), so it is `None` until then there.
    #[inline]
    pub fn version(&self) -> Option<Version> {
        self.body.version()
    }

    /// Take the body stream.
    #[inline]
    pub fn into_body(self) -> BodyStream {
        self.body
    }

    /// Collect the whole body.
    ///
    /// # Errors
    /// The body stream's error.
    #[inline]
    pub async fn bytes(self) -> Result<Bytes, NetError> {
        self.bytes_limited(None).await
    }

    /// Collect the whole body, failing with [`NetError::BodyLimit`] past `max` bytes.
    /// A body that arrives as one chunk is returned as is (no copy); a
    /// longer one is gathered into one buffer sized by `Content-Length`
    /// (capped by `max`) that keeps no growth slack.
    ///
    /// # Errors
    /// The body stream's error, or [`NetError::BodyLimit`].
    pub async fn bytes_limited(self, max: Option<u64>) -> Result<Bytes, NetError> {
        let hint = crate::reactor::expected_len(self.status, &self.headers)
            .map(|n| max.map_or(n, |m| n.min(m)))
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        let mut body = self.body;
        let mut first: Option<Bytes> = None;
        let mut out: Vec<u8> = Vec::new();
        let mut len = 0u64;
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            let chunk = chunk?;
            len = len.saturating_add(chunk.len() as u64);
            if let Some(limit) = max
                && len > limit
            {
                return Err(NetError::BodyLimit(limit));
            }
            if chunk.is_empty() {
                continue;
            }
            // Accumulate only once a second chunk shows up.
            match first.take() {
                None if out.is_empty() => first = Some(chunk),
                held => {
                    if let Some(held) = held {
                        let want = hint.max(held.len() + chunk.len());
                        // A lying `Content-Length` must not abort the process.
                        let _ = out.try_reserve_exact(want);
                        out.extend_from_slice(&held);
                    }
                    out.extend_from_slice(&chunk);
                }
            }
        }
        if out.capacity() - out.len() > out.len() / 8 {
            out.shrink_to_fit(); // no `Content-Length`, or a wrong one
        }
        Ok(first.unwrap_or_else(|| out.into()))
    }

    /// Collect the body as UTF-8.
    ///
    /// # Errors
    /// Body error, or [`NetError::Protocol`] for invalid UTF-8.
    #[inline]
    pub async fn text(self) -> Result<Text, NetError> {
        Text::decode(self.bytes().await?)
    }

    /// Collect the body into any [`FromBody`].
    ///
    /// # Errors
    /// Body error or the conversion's error.
    #[inline]
    pub async fn body_as<T: FromBody>(self) -> Result<T, NetError> {
        T::from_body(self.bytes().await?)
    }

    /// Collect and decode the body with `format`.
    ///
    /// # Errors
    /// Body error or the format's decode error.
    #[inline]
    pub async fn deserialize<T: DeserializeOwned, F: Format>(
        self,
        format: F,
    ) -> Result<T, NetError> {
        format.from_bytes(self.bytes().await?)
    }

    /// Decode the body as a Server-Sent Events stream (portable over every OS backend).
    #[inline]
    pub fn events(self) -> SseStream {
        SseStream::new(self.body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(chunks: &[&'static [u8]]) -> Response {
        let (tx, body) = BodyStream::pair();
        for c in chunks {
            tx.push(Bytes::from_static(c));
        }
        tx.close();
        Response {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body,
        }
    }

    #[test]
    fn bytes_limited_single_chunk_is_not_copied() {
        let big: &'static [u8] = vec![7u8; 64 * 1024].leak();
        let b = rt::run(response(&[big]).bytes()).unwrap();
        assert_eq!(b.as_ptr(), big.as_ptr(), "returned as is");
        let b = rt::run(response(&[b"ab", big, b"cd"]).bytes()).unwrap();
        assert_eq!(b.len(), big.len() + 4);
        assert_eq!(&b[..2], b"ab");
        assert!(matches!(
            rt::run(response(&[b"ab", b"cd"]).bytes_limited(Some(3))),
            Err(NetError::BodyLimit(3))
        ));
        assert!(rt::run(response(&[]).bytes()).unwrap().is_empty());
    }

    #[test]
    fn head_validates_status() {
        assert!(Head::new(204, HeaderMap::new(), None).is_ok());
        assert!(matches!(
            Head::new(0, HeaderMap::new(), None),
            Err(NetError::Protocol(_))
        ));
        assert!(Head::new(1000, HeaderMap::new(), None).is_err());
    }
}
