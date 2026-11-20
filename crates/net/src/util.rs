//! Shared backend helpers: header / number parsing, the lock policy, a
//! fire-once completion slot and socket waiter lists.

use http::{HeaderMap, HeaderName, HeaderValue};

/// Lock `m`. One policy for every lock in the crate: a poisoned lock is
/// recovered, not propagated. The guarded state is plain data kept valid
/// between statements, and a panic contained at an OS callback boundary
/// must not turn every later callback on that object into another panic.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Decimal digits → `u64`: 1–19 ASCII digits, nothing else (no sign, no
/// whitespace), so it never overflows.
pub(crate) fn parse_u64(v: &[u8]) -> Option<u64> {
    if v.is_empty() || v.len() > 19 || !v.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(v.iter().fold(0, |n, &d| n * 10 + u64::from(d - b'0')))
}

/// The elements of the comma-separated list field `name` across all its
/// lines, trimmed (RFC 9110 §5.6.1); empty elements are kept. Borrowed
/// from the map: no allocation.
#[cfg(any(target_os = "linux", all(windows, feature = "winsock-transport")))]
pub(crate) fn list<'h>(
    headers: &'h HeaderMap,
    name: &HeaderName,
) -> impl DoubleEndedIterator<Item = &'h [u8]> + use<'h> {
    headers
        .get_all(name)
        .into_iter()
        .flat_map(|v| v.as_bytes().split(|&b| b == b','))
        .map(<[u8]>::trim_ascii)
}

/// `true` when the field `name` lists `token` (case-insensitive), e.g.
/// `Connection: close`. Nested `any`s, not [`list`]: the flattening
/// adaptor costs ~0.5 KB per caller in the size reference.
#[cfg(any(target_os = "linux", all(windows, feature = "winsock-transport")))]
pub(crate) fn has_token(headers: &HeaderMap, name: &HeaderName, token: &[u8]) -> bool {
    headers.get_all(name).iter().any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// A URI host without IPv6 brackets (`[::1]` → `::1`).
pub(crate) fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// A status whose response never has a body (1xx, 204, 304; RFC 9110 §6.4.1).
pub(crate) const fn bodyless(status: u16) -> bool {
    matches!(status, 100..=199 | 204 | 304)
}

/// The one read-size rule for every received stream: deliver what has
/// `arrived` (a transport that cannot tell passes the buffer space it has),
/// bounded by the consumer's backpressure `room`; never zero, so a read
/// always makes progress. No content-type cases, no timing heuristics.
#[cfg(all(windows, not(feature = "winsock-transport")))]
pub(crate) const fn read_len(arrived: usize, room: usize) -> usize {
    let n = if arrived < room { arrived } else { room };
    if n == 0 { 1 } else { n }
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
#[cfg(any(windows, target_os = "linux", test, kani))]
pub(crate) fn append_header_line(map: &mut HeaderMap, line: &[u8]) {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(colon) = memchr::memchr(b':', line) else {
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
#[cfg(any(target_os = "linux", test, kani))]
pub(crate) fn parse_status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let sp = memchr::memchr(b' ', rest)?;
    let code = parse_u64(rest.get(sp + 1..sp + 4)?)?;
    if rest
        .get(sp + 4)
        .is_some_and(|&b| b != b' ' && b != b'\r' && b != b'\n')
    {
        return None;
    }
    u16::try_from(code).ok()
}

/// Fire-once completion over [`rt::sync::oneshot`], carrying a
/// `Result<T, NetError>`: senders complete through `&self` (OS callbacks
/// need no `Mutex<Option<_>>`); a dropped sender resolves the receiver
/// with [`NetError::Cancelled`].
#[cfg(any(target_vendor = "apple", target_os = "linux", test))]
pub(crate) mod oneshot {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use crate::error::NetError;

    /// Completing half.
    pub(crate) struct Sender<T>(rt::sync::oneshot::Sender<Result<T, NetError>>);

    /// Awaiting half.
    pub(crate) struct Receiver<T>(rt::sync::oneshot::Receiver<Result<T, NetError>>);

    /// New pair.
    pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let (tx, rx) = rt::sync::oneshot::channel();
        (Sender(tx), Receiver(rx))
    }

    impl<T> Sender<T> {
        /// Deliver `result`; only the first completion counts.
        pub(crate) fn complete(&self, result: Result<T, NetError>) {
            let _ = self.0.complete(result);
        }
    }

    impl<T> Future for Receiver<T> {
        type Output = Result<T, NetError>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            Pin::new(&mut self.0)
                .poll(cx)
                .map(|r| r.unwrap_or(Err(NetError::Cancelled)))
        }
    }
}

/// Tasks parked on one side of a socket. The usual single waiter lives
/// inline, so register → take → wake never allocates.
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct Waiters {
    first: Option<std::task::Waker>,
    rest: Vec<std::task::Waker>,
}

#[cfg(windows)]
impl Waiters {
    /// None (usable in a `static`).
    #[cfg(feature = "winsock-transport")]
    pub(crate) const fn new() -> Self {
        Self {
            first: None,
            rest: Vec::new(),
        }
    }

    pub(crate) fn register(&mut self, cx: &std::task::Context<'_>) {
        let w = cx.waker();
        match &self.first {
            None => self.first = Some(w.clone()),
            Some(f) if f.will_wake(w) => {}
            Some(_) if self.rest.iter().any(|r| r.will_wake(w)) => {}
            Some(_) => self.rest.push(w.clone()),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// Registered tasks (tests).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        usize::from(self.first.is_some()) + self.rest.len()
    }

    /// Move the waiters out (woken after the state lock is released).
    pub(crate) fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Forget `w` (its future was dropped).
    pub(crate) fn remove(&mut self, w: &std::task::Waker) {
        if self.first.as_ref().is_some_and(|f| f.will_wake(w)) {
            self.first = self.rest.pop();
        } else {
            self.rest.retain(|r| !r.will_wake(w));
        }
    }

    pub(crate) fn wake(self) {
        self.first
            .into_iter()
            .chain(self.rest)
            .for_each(std::task::Waker::wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    use crate::error::NetError;

    #[test]
    fn header_line_edge_cases() {
        let mut map = HeaderMap::new();
        for line in [
            &b"Content-Type: text/plain\r\n"[..],
            b"not-a-header\r\n",
            b"\r\n",
            b"Bad : space-before-colon\r\n",
            b": empty-name\r\n",
            b"X-Empty:\r\n",
            b"X-Colon: a:b:c \r\n",
            b"X-Latin1: caf\xe9\r\n",
            b"Set-Cookie: a=1\r\n",
            b"Set-Cookie: b=2\n",
        ] {
            append_header_line(&mut map, line);
        }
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
    fn oneshot_first_completion_wins() {
        let (tx, mut rx) = oneshot::channel::<u32>();
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        tx.complete(Ok(7));
        tx.complete(Ok(8));
        assert!(matches!(
            Pin::new(&mut rx).poll(&mut cx),
            Poll::Ready(Ok(7))
        ));
    }

    #[test]
    fn oneshot_sender_drop_cancels() {
        let (tx, mut rx) = oneshot::channel::<u32>();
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
            assert!(code <= 999);
        }
    }

    /// Arbitrary short header lines never panic and never yield an empty name.
    #[kani::proof]
    #[kani::unwind(10)]
    fn append_header_line_total() {
        let line: [u8; 8] = kani::any();
        let mut map = http::HeaderMap::new();
        super::append_header_line(&mut map, &line);
        assert!(map.len() <= 1);
    }
}
