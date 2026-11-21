use bytes::Bytes;
use http::{HeaderMap, StatusCode, Version};

use crate::codec::{Decode, Text};
use crate::error::NetError;
use crate::reactor::BodyStream;
use crate::sse::{SseDecoder, SseStream};

/// Final response head delivered by a backend.
#[derive(Debug)]
pub(crate) struct Head {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub version: Option<Version>,
}

impl Head {
    /// Validate a raw status code.
    #[cfg(any(not(windows), test))]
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

    /// Collect the whole body.
    ///
    /// # Errors
    /// The body stream's error.
    #[inline]
    pub async fn bytes(self) -> Result<Bytes, NetError> {
        self.collect(None).await
    }

    /// Collect the whole body, failing with [`NetError::BodyLimit`] past `max` bytes.
    /// A body that arrives as one chunk is returned as is (no copy); a
    /// longer one is gathered into one buffer, grown towards
    /// `Content-Length` (capped by `max`) as bytes arrive, and shrunk when
    /// it ends with more than an eighth spare.
    ///
    /// # Errors
    /// The body stream's error, or [`NetError::BodyLimit`].
    #[inline]
    pub async fn bytes_limited(self, max: u64) -> Result<Bytes, NetError> {
        self.collect(Some(max)).await
    }

    async fn collect(self, max: Option<u64>) -> Result<Bytes, NetError> {
        let hint = crate::reactor::expected_len(self.status, &self.headers)
            .map(|n| max.map_or(n, |m| n.min(m)))
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        drop(self.headers);
        let mut body = self.body;
        let mut first: Option<Bytes> = None;
        let mut out: Vec<u8> = Vec::new();
        let mut len = 0u64;
        while let Some(chunk) = body.next_chunk().await {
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
                    let held = held.unwrap_or_default();
                    let need = out.len() + held.len() + chunk.len();
                    if need > out.capacity() {
                        let target = reserve_target(need, hint);
                        out.try_reserve_exact(target - out.len()).map_err(|_| {
                            NetError::io(format!("no memory for a {target}-byte body"))
                        })?;
                    }
                    out.extend_from_slice(&held);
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
        Text::try_from(self.bytes().await?)
    }

    /// Collect the body and decode it with `codec`.
    ///
    /// # Errors
    /// Body error or the codec's decode error.
    #[inline]
    pub async fn decode<T, C: Decode<T>>(self, codec: C) -> Result<T, NetError> {
        codec.decode(self.bytes().await?)
    }

    /// Decode the body as a Server-Sent Events stream (portable over every OS backend).
    #[inline]
    pub fn events(self) -> SseStream {
        self.body.frames(SseDecoder::default())
    }
}

/// The capacity to grow a collected body to once it needs `need` bytes:
/// towards the declared length `hint` (`0`: none), but never more than
/// twice what arrived (1 MiB at least) ahead of it, since a declared
/// length is only the server's claim and a large heap block is committed
/// memory; geometric past the claim.
fn reserve_target(need: usize, hint: usize) -> usize {
    const AHEAD_MIN: usize = 1 << 20;
    let doubled = need.saturating_mul(2);
    if hint >= need {
        hint.min(doubled.max(AHEAD_MIN))
    } else {
        doubled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lying `Content-Length` commits nothing ahead of the bytes that
    /// arrived; an honest one is reached in a few doublings, exactly.
    #[test]
    fn reservation_follows_arrival() {
        assert_eq!(reserve_target(4, 4_000_000_000), 1 << 20);
        assert_eq!(reserve_target(3 << 20, 4_000_000_000), 6 << 20);
        assert_eq!(reserve_target(10, 100), 100, "a small claim at once");
        let mut cap = 0;
        let mut grows = 0;
        for need in (16 * 1024..=10_000_000).step_by(16 * 1024) {
            if need > cap {
                cap = reserve_target(need, 10_000_000);
                grows += 1;
            }
        }
        assert!(cap <= 10_000_000 && grows <= 5, "{cap} after {grows}");
        assert_eq!(reserve_target(50, 0), 100, "geometric without a claim");
        assert_eq!(reserve_target(50, 40), 100, "and past one");
    }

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
            rt::run(response(&[b"ab", b"cd"]).bytes_limited(3)),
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
