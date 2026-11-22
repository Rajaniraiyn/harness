//! Shared backend helpers: header / number parsing, the lock policy, a
//! fire-once completion slot and socket waiter lists.

use http::{HeaderMap, HeaderName, HeaderValue};

use crate::error::NetError;

/// Lock `m`. One policy for every lock in the crate: a poisoned lock is
/// recovered, not propagated. The guarded state is plain data kept valid
/// between statements, and a panic contained at an OS callback boundary
/// must not turn every later callback on that object into another panic.
///
/// Release builds abort on panic (`panic = "abort"`), so containment and
/// poison recovery — here and at every `rt::os_callback` boundary — act
/// in unwinding builds (tests, dev) only; a shipped build must not panic
/// on any input, which is why every parser below is total.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Decimal digits → `u64`: ASCII digits only (no sign, no whitespace), any
/// value `u64` holds; `None` past it.
pub(crate) fn parse_u64(v: &[u8]) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.iter().try_fold(0u64, |n, &d| {
        let d = d.checked_sub(b'0').filter(|&d| d < 10)?;
        n.checked_mul(10)?.checked_add(u64::from(d))
    })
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

/// Most fields one response head may carry (names and repeats together).
/// The OS stacks bound a head by bytes (curl < 8.3 not even that); this
/// bounds the map built from it, which `http` would grow until it panics
/// at 32,768 names: an abort, in a release build, chosen by the server.
pub(crate) const MAX_HEAD_FIELDS: usize = 1024;

/// The error for a head over [`MAX_HEAD_FIELDS`].
#[cold]
pub(crate) fn head_too_large() -> NetError {
    NetError::Protocol(format!("response head over {MAX_HEAD_FIELDS} fields"))
}

/// Append a raw header; invalid names / values (CTL bytes, empty name) are
/// skipped.
///
/// # Errors
/// The head is over [`MAX_HEAD_FIELDS`] ([`head_too_large`]).
#[inline]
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
    map.try_append(n, v).map(drop).map_err(|_| head_too_large())
}

/// Parse a single raw `Name: value` header line (optionally CRLF-terminated) into `map`.
/// Works on bytes — non-UTF-8 (obs-text) values are kept.
///
/// # Errors
/// As [`try_append_header_bytes`].
#[cfg(any(windows, target_os = "linux", test, kani))]
pub(crate) fn append_header_line(map: &mut HeaderMap, line: &[u8]) -> Result<(), NetError> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(colon) = memchr::memchr(b':', line) else {
        return Ok(());
    };
    let name = &line[..colon];
    let value = line[colon + 1..].trim_ascii();
    // RFC 9112 §5.1: no whitespace between field name and colon.
    if name.is_empty() || name.last().is_some_and(u8::is_ascii_whitespace) {
        return Ok(());
    }
    try_append_header_bytes(map, name, value)
}

/// A header map for `Debug`, credential values
/// ([`crate::policy::is_credential`]) hidden.
pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a HeaderMap);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self.0 {
            if crate::policy::is_credential(name, value) {
                map.entry(name, &format_args!("<redacted>"));
            } else {
                map.entry(name, value);
            }
        }
        map.finish()
    }
}

/// A URL for `Debug`, its userinfo (`user:password@`) hidden.
pub(crate) struct RedactedUrl<'a>(pub(crate) &'a str);

impl std::fmt::Debug for RedactedUrl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = self.0;
        let start = url.find("://").map_or(0, |i| i + 3);
        let end = url[start..]
            .find(['/', '?', '#'])
            .map_or(url.len(), |i| start + i);
        match url[start..end].rfind('@') {
            Some(at) => write!(
                f,
                "\"{}<redacted>@{}\"",
                &url[..start],
                url[start + at + 1..].escape_debug()
            ),
            None => std::fmt::Debug::fmt(url, f),
        }
    }
}

/// Status code from an `HTTP/x[.y] NNN reason` line.
#[cfg(any(target_os = "linux", test, kani))]
pub(crate) fn parse_status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let sp = memchr::memchr(b' ', rest)?;
    let code = parse_u64(rest.get(sp + 1..sp + 4)?)?;
    let ends = matches!(rest.get(sp + 4), None | Some(b' ' | b'\r' | b'\n'));
    ends.then(|| u16::try_from(code).ok()).flatten()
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
///
/// Two ways in. [`Self::register`] is for a waiter that stays until the
/// next [`Self::take`]: one entry per task, however often it polls. A
/// future that can be dropped while parked joins with its own [`Slot`]
/// ([`Self::join`] / [`Self::leave`]): one entry per slot, so two futures
/// of one task (one waker) each own an entry, and dropping one never
/// unregisters the other.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Default)]
pub(crate) struct Waiters {
    first: Option<std::task::Waker>,
    rest: Vec<std::task::Waker>,
    /// Bumped by every [`Self::take`]: a [`Slot`] joined in an earlier
    /// epoch was taken (and woken) with it and owns no entry any more.
    epoch: u64,
}

/// A future's entry in a [`Waiters`] list ([`Waiters::join`]).
#[cfg(any(windows, target_os = "linux"))]
#[derive(Debug, Default)]
pub(crate) struct Slot(Option<(std::task::Waker, u64)>);

#[cfg(any(windows, target_os = "linux"))]
impl Slot {
    /// Joined some list once (its entry may have been taken since).
    #[cfg(not(feature = "winsock-transport"))]
    pub(crate) fn joined(&self) -> bool {
        self.0.is_some()
    }

    /// Joined with `w` (in some epoch: only the list knows whether the
    /// entry is still there).
    #[cfg(feature = "winsock-transport")]
    pub(crate) fn holds(&self, w: &std::task::Waker) -> bool {
        self.0.as_ref().is_some_and(|(mine, _)| mine.will_wake(w))
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Waiters {
    /// None (usable in a `static`).
    #[cfg(feature = "winsock-transport")]
    pub(crate) const fn new() -> Self {
        Self {
            first: None,
            rest: Vec::new(),
            epoch: 0,
        }
    }

    /// Wake `cx`'s task at the next [`Self::take`] (once, however often it
    /// registers).
    #[cfg(windows)]
    pub(crate) fn register(&mut self, cx: &std::task::Context<'_>) {
        let w = cx.waker();
        match &self.first {
            None => self.first = Some(w.clone()),
            Some(f) if f.will_wake(w) => {}
            Some(_) if self.rest.iter().any(|r| r.will_wake(w)) => {}
            Some(_) => self.rest.push(w.clone()),
        }
    }

    /// Park the future that owns `slot`: a re-poll keeps its one entry, a
    /// new waker replaces it.
    pub(crate) fn join(&mut self, cx: &std::task::Context<'_>, slot: &mut Slot) {
        let w = cx.waker();
        if let Some((mine, epoch)) = &slot.0
            && *epoch == self.epoch
        {
            if mine.will_wake(w) {
                return;
            }
            let old = mine.clone();
            self.remove_one(&old);
        }
        if self.first.is_none() {
            self.first = Some(w.clone());
        } else {
            self.rest.push(w.clone());
        }
        slot.0 = Some((w.clone(), self.epoch));
    }

    /// The future that owns `slot` is gone: drop its entry, if it still has one.
    pub(crate) fn leave(&mut self, slot: &mut Slot) {
        if let Some((mine, epoch)) = slot.0.take()
            && epoch == self.epoch
        {
            self.remove_one(&mine);
        }
    }

    /// One entry of `w` (of several, when one task joined more than once).
    fn remove_one(&mut self, w: &std::task::Waker) {
        if self.first.as_ref().is_some_and(|f| f.will_wake(w)) {
            self.first = self.rest.pop();
        } else if let Some(i) = self.rest.iter().position(|r| r.will_wake(w)) {
            self.rest.swap_remove(i);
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
        self.epoch = self.epoch.wrapping_add(1);
        Self {
            first: self.first.take(),
            rest: std::mem::take(&mut self.rest),
            epoch: 0,
        }
    }

    /// Forget `w` (a [`Self::register`]ed future was dropped).
    #[cfg(feature = "winsock-transport")]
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
            append_header_line(&mut map, line).unwrap();
        }
        assert_eq!(map.get("content-type").unwrap(), "text/plain");
        assert_eq!(map.get("x-empty").unwrap(), "");
        assert_eq!(map.get("x-colon").unwrap(), "a:b:c");
        assert_eq!(map.get("x-latin1").unwrap().as_bytes(), b"caf\xe9");
        assert_eq!(map.get_all("set-cookie").iter().count(), 2);
        assert!(!map.contains_key("bad"));
        assert_eq!(map.len(), 6);
    }

    /// A server choosing the head's size gets an error, not an abort: past
    /// 32,768 distinct names `HeaderMap::append` panics.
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
        assert_eq!(map.len(), super::MAX_HEAD_FIELDS);
        // Repeats of one name count too.
        let mut map = HeaderMap::new();
        let over = (0..=super::MAX_HEAD_FIELDS)
            .map(|_| super::try_append_header_bytes(&mut map, b"set-cookie", b"a=1"))
            .filter(Result::is_err)
            .count();
        assert_eq!(over, 1);
    }

    #[test]
    fn redacted_url() {
        let f = |u: &str| format!("{:?}", super::RedactedUrl(u));
        assert_eq!(
            f("https://u:p@h.example/x@y"),
            "\"https://<redacted>@h.example/x@y\""
        );
        assert_eq!(f("https://h.example/a@b"), "\"https://h.example/a@b\"");
        assert_eq!(f("/path"), "\"/path\"");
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

    #[cfg(any(windows, target_os = "linux"))]
    mod waiters {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Wake, Waker};

        use crate::util::{Slot, Waiters};

        struct Count(AtomicUsize);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn task() -> (Arc<Count>, Waker) {
            let count = Arc::new(Count(AtomicUsize::new(0)));
            (Arc::clone(&count), Waker::from(count))
        }

        /// Two futures of one task (one waker): dropping either leaves the
        /// other parked (a waker-keyed removal lost the survivor's wakeup).
        #[test]
        fn sibling_slots_keep_their_own_entry() {
            let (count, waker) = task();
            let cx = Context::from_waker(&waker);
            let mut w = Waiters::default();
            let (mut a, mut b) = (Slot::default(), Slot::default());
            w.join(&cx, &mut a);
            w.join(&cx, &mut b);
            w.join(&cx, &mut b); // a re-poll keeps one entry
            assert_eq!(w.len(), 2);
            w.leave(&mut a);
            assert_eq!(w.len(), 1);
            w.take().wake();
            assert_eq!(count.0.load(Ordering::SeqCst), 1, "the survivor is woken");
            // Taken (and woken) already: leaving now removes nobody else's.
            let mut c = Slot::default();
            w.join(&cx, &mut c);
            w.leave(&mut b);
            assert_eq!(w.len(), 1, "c's entry survives b's late leave");
            w.leave(&mut c);
            assert!(w.is_empty());
        }

        /// A future re-polled from another task moves its entry: the old
        /// waker is neither kept nor woken.
        #[test]
        fn a_new_waker_replaces_the_entry() {
            let (old, old_waker) = task();
            let (new, new_waker) = task();
            let mut w = Waiters::default();
            let mut slot = Slot::default();
            w.join(&Context::from_waker(&old_waker), &mut slot);
            w.join(&Context::from_waker(&new_waker), &mut slot);
            assert_eq!(w.len(), 1);
            w.take().wake();
            assert_eq!(old.0.load(Ordering::SeqCst), 0);
            assert_eq!(new.0.load(Ordering::SeqCst), 1);
        }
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
        let _ = super::append_header_line(&mut map, &line);
        assert!(map.len() <= 1);
    }
}
