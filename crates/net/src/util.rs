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
pub(crate) fn try_append_header(map: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(n), Ok(v)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
        map.append(n, v);
    }
}

/// Parse a single `Name: value` header line into `map`.
#[inline]
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn append_header_line(map: &mut HeaderMap, line: &str) {
    let Some((k, v)) = line.split_once(':') else {
        return;
    };
    try_append_header(map, k.trim(), v.trim());
}

#[inline]
pub(crate) fn complete_meta(
    slot: &Mutex<Option<OneshotSender<ResponseMeta>>>,
    result: Result<ResponseMeta, NetError>,
) {
    if let Some(tx) = lock(slot).take() {
        tx.complete(result);
    }
}

#[inline]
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

pub(crate) struct OneshotSender<T> {
    inner: Arc<OneshotInner<T>>,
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
                inner: Arc::clone(&inner),
            },
            Self { inner },
        )
    }
}

impl<T> OneshotSender<T> {
    #[inline]
    pub(crate) fn complete(&self, result: Result<T, NetError>) {
        {
            let mut slot = lock(&self.inner.state);
            if slot.is_none() {
                *slot = Some(result);
            }
        }
        self.inner.waker.wake();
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

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub fn status_or_500_bounds() {
        assert!(status_or_500(200) == StatusCode::OK);
        assert!(status_or_500(404) == StatusCode::NOT_FOUND);
        assert!(status_or_500(9999) == StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[cfg(test)]
    pub fn append_header_line_parses() {
        let mut map = HeaderMap::new();
        append_header_line(&mut map, "Content-Type: text/plain");
        append_header_line(&mut map, "not-a-header");
        assert!(map.get("content-type").unwrap() == "text/plain");
        assert!(map.len() == 1);
    }

    #[cfg(test)]
    pub fn oneshot_complete_then_poll() {
        use std::task::Waker;

        let (tx, mut rx) = Oneshot::<u32>::channel();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        tx.complete(Ok(7));
        match Pin::new(&mut rx).poll(&mut cx) {
            Poll::Ready(Ok(7)) => {}
            _ => panic!("expected Ok(7)"),
        }
    }

    #[cfg(test)]
    pub fn oneshot_double_complete_keeps_first() {
        use std::task::Waker;

        let (tx, mut rx) = Oneshot::<u32>::channel();
        tx.complete(Ok(1));
        tx.complete(Ok(2));
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(&mut rx).poll(&mut cx) {
            Poll::Ready(Ok(1)) => {}
            _ => panic!("expected first value"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn status_or_500_bounds() {
        checks::status_or_500_bounds();
    }

    #[test]
    fn append_header_line_parses() {
        checks::append_header_line_parses();
    }

    #[test]
    fn oneshot_complete_then_poll() {
        checks::oneshot_complete_then_poll();
    }

    #[test]
    fn oneshot_double_complete_keeps_first() {
        checks::oneshot_double_complete_keeps_first();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn status_or_500_bounds() {
        super::checks::status_or_500_bounds();
    }
}
