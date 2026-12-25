//! Small shared helpers: the lock policy, number and header-line parsing,
//! `Debug` redaction, a fire-once completion slot and an id table. All
//! pure (no OS calls).

use std::fmt::{self, Write as _};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::http::{HeaderMap, HeaderName, HeaderValue};

use crate::error::NetError;

/// Lock `m`. One policy for every lock in the crate: a poisoned lock is
/// recovered, never propagated. Guarded state is plain data kept valid
/// between statements, and a panic contained at an OS callback boundary
/// must not turn every later callback on that object into another panic.
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// ASCII decimal digits → `u64` (no sign, no whitespace, not empty);
/// `None` past `u64::MAX`.
pub(crate) fn parse_u64(v: &[u8]) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.iter().try_fold(0u64, |n, &d| {
        let d = d.checked_sub(b'0').filter(|&d| d < 10)?;
        n.checked_mul(10)?.checked_add(u64::from(d))
    })
}

/// A URI host without IPv6 brackets (`[::1]` → `::1`).
pub(crate) fn unbracket(host: &str) -> &str {
    host.strip_circumfix('[', ']').unwrap_or(host)
}

/// A status whose response never has a body (1xx, 204, 304; RFC 9110 §6.4.1).
pub(crate) const fn bodyless(status: u16) -> bool {
    matches!(status, 100..=199 | 204 | 304)
}

/// The read-size rule for a pull-style backend: what has `arrived` (or the
/// buffer space it has when it cannot tell), bounded by the consumer's
/// backpressure `room`; never zero, so a read always makes progress.
#[cfg_attr(
    not(any(windows, test, kani)),
    expect(dead_code, reason = "WinHTTP sizes reads with it")
)]
pub(crate) const fn read_len(arrived: usize, room: usize) -> usize {
    let n = if arrived < room { arrived } else { room };
    if n == 0 { 1 } else { n }
}

/// `true` when the list field `name` names `token` (case-insensitive),
/// e.g. `Connection: close`.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack parses heads")
)]
pub(crate) fn has_token(headers: &HeaderMap, name: &HeaderName, token: &[u8]) -> bool {
    headers.get_all(name).any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// Most fields one response head may carry (names and repeats together).
/// Bounds the memory a server can make us keep, and every lookup.
pub const MAX_HEAD_FIELDS: usize = 1024;

/// The error for a head over [`MAX_HEAD_FIELDS`].
#[cold]
pub(crate) fn head_too_large() -> NetError {
    NetError::Protocol(format!("response head over {MAX_HEAD_FIELDS} fields"))
}

/// Append a raw header; an invalid name or value is skipped.
///
/// # Errors
/// The head is over [`MAX_HEAD_FIELDS`].
pub(crate) fn try_append_header_bytes(
    map: &mut HeaderMap,
    name: &[u8],
    value: &[u8],
) -> Result<(), NetError> {
    let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value)) else {
        return Ok(());
    };
    if map.len() >= MAX_HEAD_FIELDS {
        return Err(head_too_large());
    }
    map.append(n, v);
    Ok(())
}

/// Parse one raw `Name: value` line (optionally CRLF-terminated) into `map`.
/// No colon, an empty name or whitespace before the colon → skipped;
/// value trimmed; obs-text (non-UTF-8) kept.
///
/// # Errors
/// As [`try_append_header_bytes`].
#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads natively")
)]
pub(crate) fn append_header_line(map: &mut HeaderMap, line: &[u8]) -> Result<(), NetError> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return Ok(());
    };
    let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii());
    // RFC 9112 §5.1: no whitespace between the field name and the colon.
    if name.is_empty() || name.last().is_some_and(u8::is_ascii_whitespace) {
        return Ok(());
    }
    try_append_header_bytes(map, name, value)
}

/// Status code of an `HTTP/x[.y] NNN[ reason]` line: exactly three digits
/// followed by the end, a space, CR or LF.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack parses heads")
)]
pub(crate) fn parse_status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let sp = rest.iter().position(|&b| b == b' ')?;
    let code = parse_u64(rest.get(sp + 1..sp + 4)?)?;
    let ends = matches!(rest.get(sp + 4), None | Some(b' ' | b'\r' | b'\n'));
    ends.then(|| u16::try_from(code).ok()).flatten()
}

/// Text that is not known to be fit for a terminal: what is not printable
/// ASCII shows as U+FFFD.
pub(crate) struct Plain<'a>(pub(crate) &'a str);

impl fmt::Display for Plain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.chars().try_for_each(|c| {
            let fit = c == ' ' || c.is_ascii_graphic();
            f.write_char(if fit { c } else { char::REPLACEMENT_CHARACTER })
        })
    }
}

/// A URL for `Debug` with its userinfo (`user:password@`) hidden: an `@`
/// inside the authority (before the first `/ ? #` after `://`).
pub(crate) struct RedactedUrl<'a>(pub(crate) &'a str);

impl fmt::Debug for RedactedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = self.0;
        let start = url.find("://").map_or(0, |i| i + 3);
        let end = url[start..]
            .find(['/', '?', '#'])
            .map_or(url.len(), |i| start + i);
        f.write_str("\"")?;
        let shown = match url[start..end].rfind('@') {
            Some(at) => {
                write!(f, "{}<redacted>@", Plain(&url[..start]))?;
                &url[start + at + 1..]
            }
            None => url,
        };
        write!(f, "{}\"", Plain(shown))
    }
}

/// [`rt::sync::oneshot`] carrying `Result<T, NetError>`: the first
/// completion wins, and a sender dropped without completing resolves the
/// receiver with [`NetError::Cancelled`].
#[cfg(feature = "ws")]
pub(crate) mod oneshot {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use rt::sync::oneshot;

    use crate::error::NetError;

    /// Completing half (`&self`: OS callbacks need no `Mutex<Option<_>>`).
    #[derive(Debug)]
    pub(crate) struct Sender<T>(oneshot::Sender<Result<T, NetError>>);

    /// Awaiting half.
    #[derive(Debug)]
    pub(crate) struct Receiver<T>(oneshot::Receiver<Result<T, NetError>>);

    /// A new pair.
    pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let (tx, rx) = oneshot::channel();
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

/// Values by id, kept sorted. Ids come from a counter, so an insert is a
/// push at the end; lookups are a binary search and iteration is dense.
/// Used where a map holds what one client has in flight.
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP carries the transfer in its context")
)]
pub(crate) struct Table<T>(Vec<(usize, T)>);

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "each backend uses its own part")
)]
impl<T> Table<T> {
    fn find(&self, id: usize) -> Result<usize, usize> {
        self.0.binary_search_by_key(&id, |e| e.0)
    }

    /// Add `value`; it replaces the one stored under `id`, if any.
    pub(crate) fn insert(&mut self, id: usize, value: T) {
        match self.find(id) {
            Ok(i) => self.0[i].1 = value,
            Err(i) => self.0.insert(i, (id, value)),
        }
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut T> {
        let i = self.find(id).ok()?;
        Some(&mut self.0[i].1)
    }

    pub(crate) fn remove(&mut self, id: usize) -> Option<T> {
        let i = self.find(id).ok()?;
        Some(self.0.remove(i).1)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.0.iter_mut().map(|e| &mut e.1)
    }
}

impl<T> IntoIterator for Table<T> {
    type Item = T;
    type IntoIter = std::iter::Map<std::vec::IntoIter<(usize, T)>, fn((usize, T)) -> T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter().map(|e| e.1)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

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
            append_header_line(&mut map, line).unwrap();
        }
        assert_eq!(map.get("content-type").unwrap(), "text/plain");
        assert_eq!(map.get("x-empty").unwrap(), "");
        assert_eq!(map.get("x-colon").unwrap(), "a:b:c");
        assert_eq!(map.get("x-latin1").unwrap().as_bytes(), b"caf\xe9");
        assert_eq!(map.get_all("set-cookie").count(), 2);
        assert!(!map.contains_key("bad"));
        assert_eq!(map.len(), 6);
    }

    #[test]
    fn head_field_cap() {
        let mut map = HeaderMap::new();
        let mut err = None;
        for i in 0..40_000 {
            if let Err(e) = append_header_line(&mut map, format!("h{i}: v\r\n").as_bytes()) {
                err = Some(e);
                break;
            }
        }
        assert!(matches!(err, Some(NetError::Protocol(_))), "{err:?}");
        assert_eq!(map.len(), MAX_HEAD_FIELDS);
        let mut map = HeaderMap::new();
        let over = (0..=MAX_HEAD_FIELDS)
            .map(|_| try_append_header_bytes(&mut map, b"set-cookie", b"a=1"))
            .filter(Result::is_err)
            .count();
        assert_eq!(over, 1, "repeats of one name count too");
    }

    #[test]
    fn redacted_url() {
        let f = |u: &str| format!("{:?}", RedactedUrl(u));
        assert_eq!(
            f("https://u:p@h.example/x@y"),
            "\"https://<redacted>@h.example/x@y\""
        );
        assert_eq!(f("https://h.example/a@b"), "\"https://h.example/a@b\"");
        assert_eq!(f("/path"), "\"/path\"");
        assert_eq!(
            f("/\u{1b}[2J"),
            "\"/\u{fffd}[2J\"",
            "nothing for a terminal"
        );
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
    fn tokens_and_numbers() {
        let mut h = HeaderMap::new();
        h.append(
            crate::http::HeaderName::from_static("connection"),
            HeaderValue::from_static("keep-alive, Close"),
        );
        assert!(has_token(&h, &crate::http::header::CONNECTION, b"close"));
        assert!(!has_token(&h, &crate::http::header::CONNECTION, b"upgrade"));
        assert_eq!(parse_u64(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_u64(b"18446744073709551616"), None);
        assert_eq!(parse_u64(b""), None);
        assert_eq!(parse_u64(b"+1"), None);
        assert_eq!(read_len(0, 10), 1);
        assert_eq!(read_len(5, 3), 3);
    }

    pub(crate) struct Count(pub(crate) AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A waker that counts its wakes.
    pub(crate) fn task() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        (Arc::clone(&count), Waker::from(count))
    }

    #[test]
    fn oneshot_first_completion_wins() {
        let (tx, mut rx) = oneshot::channel::<u32>();
        let (count, waker) = task();
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut rx).poll(&mut cx).is_pending());
        tx.complete(Ok(7));
        tx.complete(Ok(8));
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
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
