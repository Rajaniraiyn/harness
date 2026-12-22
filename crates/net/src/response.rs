//! The response: final status and headers, and the streaming body.

use crate::http::{HeaderMap, StatusCode, Version};
use bytes::Bytes;

use crate::codec::{Decode, Text};
use crate::error::NetError;
use crate::exchange::BodyStream;
use crate::sse::{SseDecoder, SseStream};

/// The final hop's response.
#[derive(Debug)]
#[non_exhaustive]
pub struct Response {
    /// Status.
    pub status: StatusCode,
    /// Headers (`Content-Encoding` / `Content-Length` removed when the
    /// stack decoded the body).
    pub headers: HeaderMap,
    /// The body; dropping it before the end cancels the transfer.
    pub body: BodyStream,
}

impl Response {
    /// The negotiated protocol (Apple: known only once the body ended).
    pub fn version(&self) -> Option<Version> {
        self.body.version()
    }

    /// The whole body.
    ///
    /// # Errors
    /// The body's error.
    pub async fn bytes(self) -> Result<Bytes, NetError> {
        self.collect(None).await
    }

    /// The whole body, failing with [`NetError::BodyLimit`] once more than
    /// `max` bytes arrived (checked per chunk, before copying).
    ///
    /// # Errors
    /// [`NetError::BodyLimit`] or the body's error.
    pub async fn bytes_limited(self, max: u64) -> Result<Bytes, NetError> {
        self.collect(Some(max)).await
    }

    /// The body as UTF-8.
    ///
    /// # Errors
    /// The body's error, or [`NetError::Protocol`] for invalid UTF-8.
    pub async fn text(self) -> Result<Text, NetError> {
        Text::try_from(self.bytes().await?)
    }

    /// The body decoded by `codec`.
    ///
    /// # Errors
    /// The body's or the codec's error.
    pub async fn decode<T, C: Decode<T>>(self, codec: C) -> Result<T, NetError> {
        codec.decode(self.bytes().await?)
    }

    /// The body as Server-Sent Events.
    pub fn events(self) -> SseStream {
        self.body.frames(SseDecoder::default())
    }

    /// A single non-empty chunk comes back as is (zero copy); otherwise the
    /// buffer grows as bytes arrive ([`reserve_target`]), never trusting a
    /// claimed `Content-Length` beyond `max(2 × arrived, 1 MiB)`.
    async fn collect(self, max: Option<u64>) -> Result<Bytes, NetError> {
        let hint = crate::policy::expected_len(self.status, &self.headers)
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
            out.shrink_to_fit();
        }
        Ok(first.unwrap_or_else(|| out.into()))
    }
}

/// The capacity to grow a collecting buffer to: the claimed length while
/// it is at most `max(2 × need, 1 MiB)` ahead, else doubling.
pub(crate) fn reserve_target(need: usize, hint: usize) -> usize {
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
    use crate::rtx;

    #[test]
    fn reservation_follows_arrival() {
        assert_eq!(reserve_target(4, 4_000_000_000), 1 << 20);
        assert_eq!(reserve_target(3 << 20, 4_000_000_000), 6 << 20);
        assert_eq!(reserve_target(10, 100), 100);
        let (mut cap, mut grows) = (0, 0);
        for need in (16 * 1024..=10_000_000).step_by(16 * 1024) {
            if need > cap {
                cap = reserve_target(need, 10_000_000);
                grows += 1;
            }
        }
        assert!(cap <= 10_000_000 && grows <= 5, "{cap} after {grows}");
        assert_eq!(reserve_target(50, 0), 100);
        assert_eq!(reserve_target(50, 40), 100);
    }

    pub(crate) fn response(chunks: &[&'static [u8]]) -> Response {
        let (tx, body) = BodyStream::channel(&crate::http::Method::GET);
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
        let b = rtx::run(response(&[big]).bytes()).unwrap();
        assert_eq!(b.as_ptr(), big.as_ptr(), "returned as is");
        let b = rtx::run(response(&[b"ab", big, b"cd"]).bytes()).unwrap();
        assert_eq!(b.len(), big.len() + 4);
        assert_eq!(&b[..2], b"ab");
        assert!(matches!(
            rtx::run(response(&[b"ab", b"cd"]).bytes_limited(3)),
            Err(NetError::BodyLimit(3))
        ));
        assert!(rtx::run(response(&[]).bytes()).unwrap().is_empty());
        assert_eq!(
            &*rtx::run(response(&[b"h\xc3", b"\xa9"]).text()).unwrap(),
            "h\u{e9}"
        );
    }
}
