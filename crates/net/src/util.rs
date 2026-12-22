//! Small shared helpers: the lock policy, number and header-line parsing,
//! `Debug` redaction, a fire-once completion slot and waiter lists. All
//! pure (no OS calls).

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use http::{HeaderMap, HeaderName, HeaderValue};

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
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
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
    headers.get_all(name).iter().any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// Most fields one response head may carry (names and repeats together).
/// `http` grows a map until it panics at 32,768 names: an abort a server
/// could choose.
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
    map.try_append(n, v).map(drop).map_err(|_| head_too_large())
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

/// A header map for `Debug` with credential values
/// ([`crate::policy::is_credential`]) hidden.
pub(crate) struct RedactedHeaders<'a>(pub(crate) &'a HeaderMap);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
        match url[start..end].rfind('@') {
            Some(at) => write!(
                f,
                "\"{}<redacted>@{}\"",
                url[..start].escape_debug(),
                url[start + at + 1..].escape_debug()
            ),
            None => fmt::Debug::fmt(url, f),
        }
    }
}

/// Fire-once completion carrying `Result<T, NetError>`: the sender
/// completes through `&self` (OS callbacks need no `Mutex<Option<_>>`),
/// the first completion wins, and a sender dropped without completing
/// resolves the receiver with [`NetError::Cancelled`].
pub(crate) mod oneshot {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use crate::error::NetError;

    enum Slot<T> {
        Empty(Option<Waker>),
        Full(Result<T, NetError>),
        Done,
    }

    struct Inner<T> {
        slot: Mutex<Slot<T>>,
    }

    /// Completing half.
    pub(crate) struct Sender<T>(Arc<Inner<T>>);

    /// Awaiting half.
    pub(crate) struct Receiver<T>(Arc<Inner<T>>);

    /// A new pair.
    pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let inner = Arc::new(Inner {
            slot: Mutex::new(Slot::Empty(None)),
        });
        (Sender(Arc::clone(&inner)), Receiver(inner))
    }

    impl<T> Inner<T> {
        fn fill(&self, result: Result<T, NetError>) {
            let waker = {
                let mut slot = super::lock(&self.slot);
                let Slot::Empty(waker) = &mut *slot else {
                    return;
                };
                let waker = waker.take();
                *slot = Slot::Full(result);
                waker
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
    }

    impl<T> Sender<T> {
        /// Deliver `result`; only the first completion counts.
        pub(crate) fn complete(&self, result: Result<T, NetError>) {
            self.0.fill(result);
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            self.0.fill(Err(NetError::Cancelled));
        }
    }

    impl<T> std::fmt::Debug for Sender<T> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("oneshot::Sender")
        }
    }

    impl<T> std::fmt::Debug for Receiver<T> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("oneshot::Receiver")
        }
    }

    impl<T> Future for Receiver<T> {
        type Output = Result<T, NetError>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut slot = super::lock(&self.0.slot);
            match std::mem::replace(&mut *slot, Slot::Done) {
                Slot::Full(result) => Poll::Ready(result),
                Slot::Done => Poll::Ready(Err(NetError::Cancelled)),
                Slot::Empty(mut waker) => {
                    match &mut waker {
                        Some(w) => w.clone_from(cx.waker()),
                        None => waker = Some(cx.waker().clone()),
                    }
                    *slot = Slot::Empty(waker);
                    Poll::Pending
                }
            }
        }
    }
}

/// Tasks parked on one side of a socket. A future that may be dropped
/// while parked joins with its own [`Slot`] ([`Self::join`] /
/// [`Self::leave`]): one entry per slot, so two futures of one task each
/// own an entry and dropping one never unregisters the other.
#[derive(Default)]
#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
pub(crate) struct Waiters {
    list: Vec<std::task::Waker>,
    /// Bumped by every [`Self::take`]: a slot joined in an earlier epoch
    /// was taken (and woken) with it and owns no entry any more.
    epoch: u64,
}

/// A future's entry in a [`Waiters`] list.
#[derive(Debug, Default)]
#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
pub(crate) struct Slot(Option<(std::task::Waker, u64)>);

#[cfg_attr(
    target_vendor = "apple",
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
impl Slot {
    /// Joined some list (its entry may have been taken since).
    pub(crate) fn joined(&self) -> bool {
        self.0.is_some()
    }
}

impl fmt::Debug for Waiters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waiters")
            .field("len", &self.list.len())
            .finish_non_exhaustive()
    }
}

#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
impl Waiters {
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
        self.list.push(w.clone());
        slot.0 = Some((w.clone(), self.epoch));
    }

    /// The future that owns `slot` is gone: drop its entry, if it has one.
    pub(crate) fn leave(&mut self, slot: &mut Slot) {
        if let Some((mine, epoch)) = slot.0.take()
            && epoch == self.epoch
        {
            self.remove_one(&mine);
        }
    }

    fn remove_one(&mut self, w: &std::task::Waker) {
        if let Some(i) = self.list.iter().position(|r| r.will_wake(w)) {
            self.list.swap_remove(i);
        }
    }

    /// Nobody parked.
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Parked futures (tests).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }

    /// Move the waiters out (wake them after the state lock is released).
    pub(crate) fn take(&mut self) -> Woken {
        self.epoch = self.epoch.wrapping_add(1);
        Woken(std::mem::take(&mut self.list))
    }
}

/// Waiters taken from a list, to wake outside its lock.
#[must_use = "wake them"]
#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
pub(crate) struct Woken(Vec<std::task::Waker>);

#[cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "Apple parses heads and waits natively")
)]
impl Woken {
    /// Wake every one.
    pub(crate) fn wake(self) {
        self.0.into_iter().for_each(std::task::Waker::wake);
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(map.get_all("set-cookie").iter().count(), 2);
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
        h.append("connection", HeaderValue::from_static("keep-alive, Close"));
        assert!(has_token(&h, &http::header::CONNECTION, b"close"));
        assert!(!has_token(&h, &http::header::CONNECTION, b"upgrade"));
        assert_eq!(parse_u64(b"18446744073709551615"), Some(u64::MAX));
        assert_eq!(parse_u64(b"18446744073709551616"), None);
        assert_eq!(parse_u64(b""), None);
        assert_eq!(parse_u64(b"+1"), None);
        assert_eq!(read_len(0, 10), 1);
        assert_eq!(read_len(5, 3), 3);
    }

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

    #[test]
    fn sibling_slots_keep_their_own_entry() {
        let (count, waker) = task();
        let cx = Context::from_waker(&waker);
        let mut w = Waiters::default();
        let (mut a, mut b) = (Slot::default(), Slot::default());
        w.join(&cx, &mut a);
        w.join(&cx, &mut b);
        w.join(&cx, &mut b);
        assert_eq!(w.len(), 2, "a re-poll keeps one entry");
        w.leave(&mut a);
        assert_eq!(w.len(), 1);
        w.take().wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 1, "the survivor is woken");
        let mut c = Slot::default();
        w.join(&cx, &mut c);
        w.leave(&mut b);
        assert_eq!(w.len(), 1, "c's entry survives b's late leave");
        w.leave(&mut c);
        assert!(w.is_empty());
    }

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
