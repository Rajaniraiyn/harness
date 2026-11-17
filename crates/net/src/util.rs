//! Shared helpers for platform backends (headers, status, oneshot).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};

use crate::error::NetError;
use crate::reactor::ChunkSender;
use crate::request::Request;
use crate::response::HttpVersion;

pub(crate) type ResponseMeta = (StatusCode, HeaderMap, HttpVersion);

#[inline]
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn status_or_500(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// Body bytes for methods that may carry a payload (skips GET/HEAD).
#[inline]
pub(crate) fn request_body(req: &Request) -> Option<&Bytes> {
    req.body
        .as_ref()
        .filter(|_| !matches!(req.method, Method::GET | Method::HEAD))
        .filter(|b| !b.is_empty())
}

#[inline]
#[allow(dead_code)] // Shared backend helper (not every backend uses it).
pub(crate) fn try_append_header(map: &mut HeaderMap, name: &str, value: &str) {
    try_append_header_bytes(map, name.as_bytes(), value.as_bytes());
}

/// Append a raw header; invalid names / values (CTL bytes, empty name) are skipped.
#[inline]
pub(crate) fn try_append_header_bytes(map: &mut HeaderMap, name: &[u8], value: &[u8]) {
    if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value)) {
        map.append(n, v);
    }
}

/// Parse a single raw `Name: value` header line (optionally CRLF-terminated) into `map`.
/// Works on bytes — non-UTF-8 (obs-text) values are kept.
#[cfg(any(windows, all(target_os = "linux", not(target_os = "android")), test))]
pub(crate) fn append_header_line(map: &mut HeaderMap, line: impl AsRef<[u8]>) {
    let line = line.as_ref();
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return;
    };
    let name = &line[..colon];
    let value = line[colon + 1..].trim_ascii();
    // RFC 9112 §5.1: no whitespace between field name and colon.
    if name.is_empty() || name.last().is_some_and(u8::is_ascii_whitespace) {
        return;
    }
    try_append_header_bytes(map, name, value);
}

/// Status code from an `HTTP/x[.y] NNN reason` line.
#[cfg(any(all(target_os = "linux", not(target_os = "android")), test, kani))]
pub(crate) fn parse_status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let sp = rest.iter().position(|&b| b == b' ')?;
    let code = rest.get(sp + 1..sp + 4)?;
    if !code.iter().all(u8::is_ascii_digit)
        || rest
            .get(sp + 4)
            .is_some_and(|&b| b != b' ' && b != b'\r' && b != b'\n')
    {
        return None;
    }
    Some(code.iter().fold(0u16, |n, &d| n * 10 + u16::from(d - b'0')))
}

#[inline]
#[allow(dead_code)] // Shared backend helper.
pub(crate) fn complete_meta(
    slot: &Mutex<Option<OneshotSender<ResponseMeta>>>,
    result: Result<ResponseMeta, NetError>,
) {
    if let Some(tx) = lock(slot).take() {
        tx.complete(result);
    }
}

#[inline]
#[allow(dead_code)] // Shared backend helper.
pub(crate) fn fail_meta_and_body(
    slot: &Mutex<Option<OneshotSender<ResponseMeta>>>,
    body_tx: &ChunkSender,
    err: NetError,
) {
    complete_meta(slot, Err(err.clone()));
    body_tx.fail(err);
}

/// Single-allocation oneshot: OS callback fills `state`, then wakes the poller.
struct OneshotInner<T> {
    state: Mutex<Option<Result<T, NetError>>>,
    waker: AtomicWaker,
}

pub(crate) struct Oneshot<T> {
    inner: Arc<OneshotInner<T>>,
}

/// Completes the paired [`Oneshot`] once. Dropping it without completing
/// resolves the receiver with [`NetError::Cancelled`] (never hangs).
pub(crate) struct OneshotSender<T> {
    inner: Option<Arc<OneshotInner<T>>>,
}

impl<T> Oneshot<T> {
    #[inline]
    pub(crate) fn channel() -> (OneshotSender<T>, Self) {
        let inner = Arc::new(OneshotInner {
            state: Mutex::new(None),
            waker: AtomicWaker::new(),
        });
        (
            OneshotSender {
                inner: Some(Arc::clone(&inner)),
            },
            Self { inner },
        )
    }
}

impl<T> OneshotSender<T> {
    #[inline]
    pub(crate) fn complete(mut self, result: Result<T, NetError>) {
        if let Some(inner) = self.inner.take() {
            Self::deliver(&inner, result);
        }
    }

    fn deliver(inner: &OneshotInner<T>, result: Result<T, NetError>) {
        *lock(&inner.state) = Some(result);
        inner.waker.wake();
    }
}

impl<T> Drop for OneshotSender<T> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            Self::deliver(&inner, Err(NetError::Cancelled));
        }
    }
}

impl<T> Future for Oneshot<T> {
    type Output = Result<T, NetError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(result) = lock(&self.inner.state).take() {
            return Poll::Ready(result);
        }
        self.inner.waker.register(cx.waker());
        if let Some(result) = lock(&self.inner.state).take() {
            return Poll::Ready(result);
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;

    #[test]
    fn status_or_500_bounds() {
        assert_eq!(status_or_500(200), StatusCode::OK);
        assert_eq!(status_or_500(404), StatusCode::NOT_FOUND);
        assert_eq!(status_or_500(9999), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn header_line_edge_cases() {
        let mut map = HeaderMap::new();
        append_header_line(&mut map, "Content-Type: text/plain\r\n");
        append_header_line(&mut map, "not-a-header\r\n");
        append_header_line(&mut map, "\r\n");
        append_header_line(&mut map, "Bad : space-before-colon\r\n");
        append_header_line(&mut map, ": empty-name\r\n");
        append_header_line(&mut map, "X-Empty:\r\n");
        append_header_line(&mut map, "X-Colon: a:b:c \r\n");
        append_header_line(&mut map, b"X-Latin1: caf\xe9\r\n");
        append_header_line(&mut map, "Set-Cookie: a=1\r\n");
        append_header_line(&mut map, "Set-Cookie: b=2\n");
        assert_eq!(map.get("content-type").unwrap(), "text/plain");
        assert_eq!(map.get("x-empty").unwrap(), "");
        assert_eq!(map.get("x-colon").unwrap(), "a:b:c");
        assert_eq!(map.get("x-latin1").unwrap().as_bytes(), b"caf\xe9");
        assert_eq!(map.get_all("set-cookie").iter().count(), 2);
        assert!(!map.contains_key("bad"));
        assert_eq!(map.len(), 6);
    }

    #[test]
    fn status_line_parsing() {
        assert_eq!(parse_status_line(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_status_line(b"HTTP/2 204\r\n"), Some(204));
        assert_eq!(parse_status_line(b"HTTP/1.1 100 Continue\r\n"), Some(100));
        assert_eq!(parse_status_line(b"HTTP/3 404 \r\n"), Some(404));
        assert_eq!(parse_status_line(b"HTTP/1.1 20 OK"), None);
        assert_eq!(parse_status_line(b"HTTP/1.1 2000 OK"), None);
        assert_eq!(parse_status_line(b"Content-Type: x"), None);
    }

    #[test]
    fn oneshot_complete_then_poll() {
        let (tx, mut rx) = Oneshot::<u32>::channel();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        tx.complete(Ok(7));
        assert!(matches!(
            Pin::new(&mut rx).poll(&mut cx),
            Poll::Ready(Ok(7))
        ));
    }

    #[test]
    fn oneshot_sender_drop_cancels() {
        let (tx, mut rx) = Oneshot::<u32>::channel();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        drop(tx);
        assert!(matches!(
            Pin::new(&mut rx).poll(&mut cx),
            Poll::Ready(Err(NetError::Cancelled))
        ));
    }
}

#[cfg(kani)]
mod verify {
    /// Arbitrary bytes after the `HTTP/` prefix never panic and only yield 3-digit codes.
    #[kani::proof]
    #[kani::unwind(12)]
    fn parse_status_line_total() {
        let tail: [u8; 6] = kani::any();
        let mut line = *b"HTTP/xxxxxx";
        line[5..].copy_from_slice(&tail);
        if let Some(code) = super::parse_status_line(&line) {
            assert!((0..=999).contains(&code));
        }
    }
}
