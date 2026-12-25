//! The `WinHTTP` backend's pure decisions: error mapping, TLS failure
//! reasons, the QUIC handshake budget, the data-cost
//! reading of a connectivity hint, read sizing, the close gate's state word
//! and the HTTP/3 dial gate. No OS calls here.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Networking::WinHttp as wh;

use crate::error::{NetError, TimeoutPhase};
use crate::policy;
use crate::url::Url;

/// `WinHTTP`'s own error range (`WINHTTP_ERROR_BASE` … `WINHTTP_ERROR_LAST`).
const WINHTTP_ERRORS: std::ops::RangeInclusive<u32> = 12_000..=12_200;

/// `WINHTTP_CALLBACK_STATUS_FLAG_*` of a `SECURE_FAILURE`, with the reason
/// each one reports (in this order).
pub(super) const SECURE_FAILURE_REASONS: [(u32, &str); 8] = [
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_REV_FAILED,
        "revocation check failed",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CERT,
        "invalid certificate",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED,
        "certificate revoked",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA,
        "untrusted certificate authority",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_CN_INVALID,
        "certificate name mismatch",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_DATE_INVALID,
        "certificate expired or not yet valid",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_WRONG_USAGE,
        "certificate not valid for server auth",
    ),
    (
        wh::WINHTTP_CALLBACK_STATUS_FLAG_SECURITY_CHANNEL_ERROR,
        "secure channel error",
    ),
];

// —— errors ——

/// Win32 / `WinHTTP` error code → [`NetError`]. `api` names the failing call
/// (and decides the timeout phase: see [`timeout_phase`]).
pub(super) fn map_error(api: &'static str, code: u32) -> NetError {
    match code {
        wh::ERROR_WINHTTP_TIMEOUT => NetError::timeout(timeout_phase(api)),
        wh::ERROR_WINHTTP_OPERATION_CANCELLED => NetError::Cancelled,
        wh::ERROR_WINHTTP_NAME_NOT_RESOLVED => {
            NetError::Dns(format!("{api}: host name not resolved"))
        }
        wh::ERROR_WINHTTP_CANNOT_CONNECT | wh::ERROR_WINHTTP_CONNECTION_ERROR => {
            NetError::Connect(format!("{api}: connection failed (WinHTTP {code})"))
        }
        wh::ERROR_WINHTTP_SECURE_FAILURE
        | wh::ERROR_WINHTTP_SECURE_FAILURE_PROXY
        | wh::ERROR_WINHTTP_SECURE_CHANNEL_ERROR
        | wh::ERROR_WINHTTP_SECURE_INVALID_CA
        | wh::ERROR_WINHTTP_SECURE_INVALID_CERT
        | wh::ERROR_WINHTTP_SECURE_CERT_CN_INVALID
        | wh::ERROR_WINHTTP_SECURE_CERT_DATE_INVALID
        | wh::ERROR_WINHTTP_SECURE_CERT_REVOKED
        | wh::ERROR_WINHTTP_SECURE_CERT_REV_FAILED
        | wh::ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE => {
            NetError::Tls(format!("{api}: TLS failure (WinHTTP {code})"))
        }
        wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED
        | wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY => {
            NetError::Tls(format!("{api}: server requires a client certificate"))
        }
        wh::ERROR_WINHTTP_INVALID_URL | wh::ERROR_WINHTTP_UNRECOGNIZED_SCHEME => {
            NetError::Invalid(format!("{api}: invalid URL (WinHTTP {code})"))
        }
        // The automatic redirect limit ran out (or a hop broke the policy).
        wh::ERROR_WINHTTP_REDIRECT_FAILED => NetError::TooManyRedirects,
        wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        | wh::ERROR_WINHTTP_HEADER_SIZE_OVERFLOW
        | wh::ERROR_WINHTTP_HEADER_COUNT_EXCEEDED
        | wh::ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW
        | wh::ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW => {
            NetError::Protocol(format!("{api}: bad server response (WinHTTP {code})"))
        }
        c if WINHTTP_ERRORS.contains(&c) => NetError::backend("WinHTTP", i64::from(c), api),
        _ => NetError::os(code as i32, api),
    }
}

/// Native timeouts are armed for connect (resolve / connect / TLS, all
/// inside `WinHttpSendRequest`) and idle (every later wait). A send timeout
/// on an established connection (a stalled upload) is re-mapped to
/// [`TimeoutPhase::Idle`] by the transfer.
fn timeout_phase(api: &str) -> TimeoutPhase {
    if api == "WinHttpSendRequest" {
        TimeoutPhase::Connect
    } else {
        TimeoutPhase::Idle
    }
}

/// The API an async failure names (`WINHTTP_ASYNC_RESULT::dwResult`).
pub(super) fn api_name(id: u32) -> &'static str {
    match id {
        wh::API_RECEIVE_RESPONSE => "WinHttpReceiveResponse",
        wh::API_QUERY_DATA_AVAILABLE => "WinHttpQueryDataAvailable",
        wh::API_READ_DATA => "WinHttpReadData",
        wh::API_WRITE_DATA => "WinHttpWriteData",
        wh::API_SEND_REQUEST => "WinHttpSendRequest",
        _ => "WinHTTP request",
    }
}

/// A `SECURE_FAILURE`'s flags → [`NetError::Tls`] naming every reason.
pub(super) fn secure_failure_flags(flags: u32) -> NetError {
    let why = SECURE_FAILURE_REASONS.iter();
    let why: Vec<&str> = why.filter(|r| flags & r.0 != 0).map(|r| r.1).collect();
    NetError::Tls(if why.is_empty() {
        format!("secure failure (flags {flags:#x})")
    } else {
        why.join(", ")
    })
}

/// How a connection closed or reset before the response head shows
/// ([`policy::resend`]'s "lost"): `OPERATION_CANCELLED` is `WinHTTP`
/// aborting requests queued on the dying connection (our own cancel marks
/// the transfer done first, so it never resends).
pub(super) const fn lost_before_response(code: u32) -> bool {
    matches!(
        code,
        wh::ERROR_WINHTTP_CONNECTION_ERROR
            | wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
            | wh::ERROR_WINHTTP_OPERATION_CANCELLED
    )
}

// —— session ——

/// Most times one request goes out again: only when it went out on a reused
/// connection that closed or reset before any response byte (Chromium's
/// `ShouldResendRequest`). Never after a timeout, response bytes, or on a
/// fresh connection.
pub(super) const MAX_RESENDS: u8 = 50;

/// How long one QUIC handshake may take before a request falls back to
/// TCP (a round trip and a retransmit or two). `WinHTTP` keeps no memory of
/// a failed one; the Alt-Svc penalty bounds that to once per penalty.
pub(super) const QUIC_HANDSHAKE_MS: u32 = 2_000;

/// Millisecond timeout for `WinHttpSetTimeouts`; `None` → `0`, `WinHTTP`'s
/// "infinite". A zero duration would read as infinite: clamped to 1 ms.
pub(super) fn timeout_ms(t: Option<Duration>) -> i32 {
    t.map_or(0, policy::millis)
}

// —— reads ——

/// What `WinHTTP` releases per `WinHttpQueryDataAvailable` (its receive
/// buffer); also the largest declared body whose head is held back until
/// the body is read, so the consumer wakes once for both.
pub(super) const QUERY_RELEASE: usize = 8 * 1024;
/// Largest direct read of a declared body over plaintext: 64 KiB measured
/// 1.6x the throughput of query-sized reads at half the CPU.
pub(super) const BULK_READ: usize = 64 * 1024;
/// Over TLS: 32 KiB keeps the throughput (at 64 KiB `WinHTTP` stops
/// decrypting ahead of our reads).
pub(super) const BULK_READ_TLS: usize = 32 * 1024;
/// Declared body bytes still owed when no length was declared.
pub(super) const UNKNOWN: u64 = u64::MAX;

/// The next body read: `Some(len)` reads `len` owed bytes directly (no
/// query round trip), `None` asks `WinHttpQueryDataAvailable` first.
/// `owed` = declared bytes left ([`UNKNOWN`]: none declared); `partial` =
/// reads complete with what has arrived (`WinHttpReadDataEx`); a filling
/// read goes direct only for more than a query would release.
pub(super) fn direct_read(owed: u64, secure: bool, room: usize, partial: bool) -> Option<usize> {
    if owed == UNKNOWN {
        return None;
    }
    let owed = usize::try_from(owed).unwrap_or(usize::MAX);
    let bulk = if secure { BULK_READ_TLS } else { BULK_READ };
    let direct = owed.min(bulk).min(room);
    let least = if partial { 0 } else { QUERY_RELEASE };
    (direct > least).then_some(direct)
}

/// A declared body this small arrives with its head: hold the head back.
pub(super) fn holds_head(declared: u64) -> bool {
    (1..=QUERY_RELEASE as u64).contains(&declared)
}

// —— close gate ——

/// [`GateState`] bit: close requested; the low bits count calls in flight.
const CLOSING: u32 = 1 << 31;

/// The state word of a handle that is closed exactly once and never while
/// one of our own calls on it runs: lock-free, one atomic. The caller that
/// sees `true` from [`Self::leave`] or [`Self::request_close`] closes.
#[derive(Debug, Default)]
pub(super) struct GateState(AtomicU32);

impl GateState {
    /// Start a call; `false` once closing has started (no call then).
    pub(super) fn enter(&self) -> bool {
        self.0
            .try_update(Ordering::Acquire, Ordering::Relaxed, |s| {
                (s & CLOSING == 0).then_some(s + 1)
            })
            .is_ok()
    }

    /// End a call; `true`: a close was requested meanwhile and this was
    /// the last call out, so this caller closes.
    pub(super) fn leave(&self) -> bool {
        self.0.fetch_sub(1, Ordering::AcqRel) == CLOSING | 1
    }

    /// Ask to close; `true`: no call is in flight (and nobody closed
    /// before), so this caller closes now. Idempotent.
    pub(super) fn request_close(&self) -> bool {
        self.0.fetch_or(CLOSING, Ordering::AcqRel) == 0
    }
}

// —— HTTP/3 dial gate ——

/// The gate key of an `https` URL (FNV-1a over the lowercased host and the
/// port); `None` for anything else: HTTP/3 is `https` only, and a cleartext
/// request must never share an `https` origin's pilot. A collision only
/// shares a gate.
pub(super) fn origin_key(uri: &Url) -> Option<u64> {
    let o = Some(policy::Origin::of(uri)).filter(|o| o.secure)?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let host = o.host.bytes().map(|b| b.to_ascii_lowercase());
    for b in host.chain(o.port.to_le_bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    Some(h)
}

/// What the gate knows of an origin.
enum State<T> {
    /// Its pilot is dialing; these requests wait for it.
    Dialing(Vec<Arc<T>>),
    /// An HTTP/3 connection is pooled.
    Warm,
    /// HTTP/1.x: nothing multiplexes.
    Serial,
}

/// Origins remembered beside those dialing; the oldest is forgotten first.
pub(super) const KNOWN_MAX: usize = 16;

/// One QUIC dial per origin at a time. `WinHTTP` dials a connection for
/// every HTTP/3 request that starts while none exists (64 concurrent first
/// requests opened 45-64 QUIC connections), so the first request to a cold
/// origin pilots and the others are held until its head is written, then
/// share its connection. HTTP/2 is not gated (`WinHTTP` serves parallel
/// TCP connections faster than one).
pub(super) struct Dials<T> {
    inner: Mutex<Vec<(u64, State<T>)>>,
}

impl<T> Default for Dials<T> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Vec::new()),
        }
    }
}

impl<T> std::fmt::Debug for Dials<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dials").finish_non_exhaustive()
    }
}

/// How a request went through the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admit {
    /// Send now; nothing to report.
    Free,
    /// Send now and tell the dial how it went.
    Pilot,
    /// Send now; a fresh connection cools the origin.
    Warm,
    /// Held: the pilot sends it.
    Held,
}

/// What a pilot's early end leaves to do.
pub(super) enum Ended<T> {
    /// Nothing (no dial in flight).
    None,
    /// Fail these with the pilot's error (none: no waiters).
    Fail(Vec<Arc<T>>),
    /// Send this one as the next pilot.
    Pilot(Arc<T>),
}

impl<T> Dials<T> {
    /// Admit `t`, an HTTP/3 request to `origin` opened but not sent.
    pub(super) fn enter(&self, origin: u64, t: &Arc<T>) -> Admit {
        let mut inner = crate::util::lock(&self.inner);
        match inner.iter_mut().find(|(o, _)| *o == origin) {
            Some((_, State::Dialing(waiting))) => {
                waiting.push(Arc::clone(t));
                Admit::Held
            }
            Some((_, State::Warm)) => Admit::Warm,
            Some((_, State::Serial)) => Admit::Free,
            None => {
                inner.push((origin, State::Dialing(Vec::new())));
                Admit::Pilot
            }
        }
    }

    /// The pilot to `origin` wrote its head on a connection of `protocol`
    /// (`WINHTTP_PROTOCOL_FLAG_*`, 0 = HTTP/1.x). Returns the waiters to send.
    pub(super) fn opened(&self, origin: u64, protocol: u32) -> Vec<Arc<T>> {
        let known = if protocol & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
            Some(State::Warm)
        } else {
            (protocol == 0).then_some(State::Serial)
        };
        let mut inner = crate::util::lock(&self.inner);
        let Some(i) = dialing(&inner, origin) else {
            return Vec::new();
        };
        let (_, State::Dialing(waiting)) = inner.swap_remove(i) else {
            return Vec::new();
        };
        if let Some(known) = known {
            if inner.len() >= KNOWN_MAX
                && let Some(i) = inner
                    .iter()
                    .position(|(_, s)| !matches!(s, State::Dialing(_)))
            {
                inner.remove(i);
            }
            inner.push((origin, known));
        }
        waiting
    }

    /// The pilot to `origin` ended before its head was written (`failed` =
    /// its error): the waiters to fail, or the next pilot (the rest keep
    /// waiting for it).
    pub(super) fn ended(&self, origin: u64, failed: Option<&NetError>) -> Ended<T> {
        let mut inner = crate::util::lock(&self.inner);
        let Some(i) = dialing(&inner, origin) else {
            return Ended::None;
        };
        let (_, State::Dialing(waiting)) = &mut inner[i] else {
            return Ended::None;
        };
        if failed.is_some_and(shared) || waiting.is_empty() {
            let (_, State::Dialing(waiting)) = inner.swap_remove(i) else {
                return Ended::None;
            };
            return Ended::Fail(waiting);
        }
        Ended::Pilot(waiting.remove(0))
    }

    /// Held `t` ended: it leaves `origin`'s queue (no-op once released).
    pub(super) fn withdraw(&self, origin: u64, t: &T) {
        let mut inner = crate::util::lock(&self.inner);
        let gone = dialing(&inner, origin).and_then(|i| match &mut inner[i] {
            (_, State::Dialing(waiting)) => {
                let at = waiting
                    .iter()
                    .position(|w| std::ptr::eq(Arc::as_ptr(w), t))?;
                Some(waiting.remove(at))
            }
            _ => None,
        });
        drop(inner);
        // Its last reference may be this one: dropped outside the lock.
        drop(gone);
    }

    /// A request to warm `origin` opened a connection: the pooled one is
    /// gone, the next request pilots again.
    pub(super) fn cooled(&self, origin: u64) {
        let mut inner = crate::util::lock(&self.inner);
        inner.retain(|(o, s)| *o != origin || !matches!(s, State::Warm));
    }
}

/// Where `origin` is dialing.
fn dialing<T>(inner: &[(u64, State<T>)], origin: u64) -> Option<usize> {
    inner
        .iter()
        .position(|(o, s)| *o == origin && matches!(s, State::Dialing(_)))
}

/// A pilot's failure its waiters share: anything but its own cancellation
/// or a fault of its own request (re-dispatching on a shared one would dial
/// the origin once per waiter, in turn).
fn shared(err: &NetError) -> bool {
    !matches!(err, NetError::Cancelled | NetError::Invalid(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping() {
        assert_eq!(
            map_error("WinHttpSendRequest", wh::ERROR_WINHTTP_TIMEOUT),
            NetError::timeout(TimeoutPhase::Connect)
        );
        assert_eq!(
            map_error("WinHttpReadData", wh::ERROR_WINHTTP_TIMEOUT),
            NetError::timeout(TimeoutPhase::Idle)
        );
        assert_eq!(
            map_error("x", wh::ERROR_WINHTTP_OPERATION_CANCELLED),
            NetError::Cancelled
        );
        assert_eq!(
            map_error("x", wh::ERROR_WINHTTP_REDIRECT_FAILED),
            NetError::TooManyRedirects
        );
        assert!(matches!(
            map_error("x", wh::ERROR_WINHTTP_NAME_NOT_RESOLVED),
            NetError::Dns(_)
        ));
        assert!(matches!(
            map_error("x", wh::ERROR_WINHTTP_CANNOT_CONNECT),
            NetError::Connect(_)
        ));
        assert!(matches!(
            map_error("x", wh::ERROR_WINHTTP_CONNECTION_ERROR),
            NetError::Connect(_)
        ));
        for tls in [
            wh::ERROR_WINHTTP_SECURE_FAILURE,
            wh::ERROR_WINHTTP_SECURE_FAILURE_PROXY,
            wh::ERROR_WINHTTP_SECURE_CHANNEL_ERROR,
            wh::ERROR_WINHTTP_SECURE_INVALID_CA,
            wh::ERROR_WINHTTP_SECURE_INVALID_CERT,
            wh::ERROR_WINHTTP_SECURE_CERT_CN_INVALID,
            wh::ERROR_WINHTTP_SECURE_CERT_DATE_INVALID,
            wh::ERROR_WINHTTP_SECURE_CERT_REVOKED,
            wh::ERROR_WINHTTP_SECURE_CERT_REV_FAILED,
            wh::ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE,
            wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED,
            wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY,
        ] {
            assert!(matches!(map_error("x", tls), NetError::Tls(_)), "{tls}");
        }
        for bad in [
            wh::ERROR_WINHTTP_INVALID_URL,
            wh::ERROR_WINHTTP_UNRECOGNIZED_SCHEME,
        ] {
            assert!(matches!(map_error("x", bad), NetError::Invalid(_)));
        }
        for proto in [
            wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
            wh::ERROR_WINHTTP_HEADER_SIZE_OVERFLOW,
            wh::ERROR_WINHTTP_HEADER_COUNT_EXCEEDED,
            wh::ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW,
            wh::ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW,
        ] {
            assert!(matches!(map_error("x", proto), NetError::Protocol(_)));
        }
        // INCORRECT_HANDLE_STATE: in the WinHTTP range, unmapped.
        assert!(matches!(
            map_error("x", 12_019),
            NetError::Backend {
                domain: "WinHTTP",
                code: 12_019,
                ..
            }
        ));
        match map_error("x", 8) {
            NetError::Io(e) => assert_eq!(e.raw_os_error(), Some(8), "Win32 code kept"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn api_names() {
        assert_eq!(api_name(wh::API_RECEIVE_RESPONSE), "WinHttpReceiveResponse");
        assert_eq!(
            api_name(wh::API_QUERY_DATA_AVAILABLE),
            "WinHttpQueryDataAvailable"
        );
        assert_eq!(api_name(wh::API_READ_DATA), "WinHttpReadData");
        assert_eq!(api_name(wh::API_WRITE_DATA), "WinHttpWriteData");
        assert_eq!(api_name(wh::API_SEND_REQUEST), "WinHttpSendRequest");
        assert_eq!(api_name(99), "WinHTTP request");
        // An async send timeout is a connect timeout.
        assert_eq!(
            map_error(api_name(wh::API_SEND_REQUEST), wh::ERROR_WINHTTP_TIMEOUT),
            NetError::timeout(TimeoutPhase::Connect)
        );
    }

    #[test]
    fn secure_failure_reasons() {
        match secure_failure_flags(0x8 | 0x4) {
            NetError::Tls(m) => {
                assert_eq!(m, "certificate revoked, untrusted certificate authority");
            }
            other => panic!("{other:?}"),
        }
        match secure_failure_flags(0) {
            NetError::Tls(m) => assert_eq!(m, "secure failure (flags 0x0)"),
            other => panic!("{other:?}"),
        }
        let all = SECURE_FAILURE_REASONS.iter().fold(0, |f, (bit, _)| f | bit);
        match secure_failure_flags(all) {
            NetError::Tls(m) => assert_eq!(m.matches(", ").count(), 7),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn resend_only_for_lost_connections() {
        assert!(lost_before_response(wh::ERROR_WINHTTP_CONNECTION_ERROR));
        assert!(lost_before_response(
            wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        ));
        assert!(lost_before_response(wh::ERROR_WINHTTP_OPERATION_CANCELLED));
        assert!(!lost_before_response(wh::ERROR_WINHTTP_TIMEOUT));
        assert!(!lost_before_response(wh::ERROR_WINHTTP_CANNOT_CONNECT));
    }

    #[test]
    fn timeouts() {
        assert_eq!(timeout_ms(None), 0, "infinite");
        assert_eq!(timeout_ms(Some(Duration::ZERO)), 1, "zero is not infinite");
        assert_eq!(timeout_ms(Some(Duration::from_millis(1500))), 1500);
        assert_eq!(timeout_ms(Some(Duration::from_secs(u64::MAX))), i32::MAX);
    }

    #[test]
    fn read_sizing() {
        let room = crate::exchange::HIGH_WATER;
        assert_eq!(
            direct_read(UNKNOWN, false, room, true),
            None,
            "undeclared: query"
        );
        assert_eq!(direct_read(100, false, room, true), Some(100));
        assert_eq!(
            direct_read(100, false, room, false),
            None,
            "filling read of little"
        );
        assert_eq!(direct_read(1 << 20, false, room, false), Some(BULK_READ));
        assert_eq!(direct_read(1 << 20, true, room, false), Some(BULK_READ_TLS));
        assert_eq!(
            direct_read(1 << 20, false, 1000, true),
            Some(1000),
            "within room"
        );
        assert_eq!(direct_read(0, false, room, true), None);
        assert_eq!(direct_read(1 << 20, false, 0, true), None, "no room");
        assert!(!holds_head(0));
        assert!(holds_head(1));
        assert!(holds_head(QUERY_RELEASE as u64));
        assert!(!holds_head(QUERY_RELEASE as u64 + 1));
        assert!(!holds_head(UNKNOWN));
    }

    #[test]
    fn gate_defers_close_until_last_call() {
        let g = GateState::default();
        assert!(g.enter());
        assert!(!g.leave(), "open: nobody closes");
        assert!(g.enter());
        assert!(g.enter());
        assert!(!g.request_close(), "calls in flight: deferred");
        assert!(!g.enter(), "no new calls once closing");
        assert!(!g.leave());
        assert!(g.leave(), "last call out closes");
        assert!(!g.request_close(), "closed once");
        let idle = GateState::default();
        assert!(idle.request_close(), "nothing in flight: close now");
        assert!(!idle.request_close());
        assert!(!idle.enter());
    }

    /// Only `https` origins are gated, one key per origin.
    #[test]
    fn keys_are_https_origins() {
        let key = |u: &str| origin_key(&u.parse().unwrap());
        assert_eq!(
            key("http://a.example:443/"),
            None,
            "cleartext is never gated"
        );
        assert_eq!(key("https://A.example/x"), key("https://a.example:443/y"));
        assert_ne!(key("https://a.example/"), key("https://a.example:8443/"));
    }

    #[test]
    fn dial_gate_state_machine() {
        let gate: Dials<u32> = Dials::default();
        let (one, two, three) = (Arc::new(1), Arc::new(2), Arc::new(3));
        assert_eq!(gate.enter(7, &one), Admit::Pilot);
        assert_eq!(gate.enter(7, &two), Admit::Held);
        assert_eq!(gate.enter(7, &three), Admit::Held);
        gate.withdraw(7, &three);
        let sent = gate.opened(7, wh::WINHTTP_PROTOCOL_FLAG_HTTP3);
        assert_eq!(sent.len(), 1);
        assert!(Arc::ptr_eq(&sent[0], &two));
        assert_eq!(gate.enter(7, &three), Admit::Warm);
        gate.cooled(7);
        assert_eq!(gate.enter(7, &three), Admit::Pilot, "cold again");
        // TCP answered: waiters go, the origin stays cold.
        assert_eq!(gate.enter(7, &one), Admit::Held);
        assert_eq!(gate.opened(7, wh::WINHTTP_PROTOCOL_FLAG_HTTP2).len(), 1);
        assert_eq!(gate.enter(7, &one), Admit::Pilot);
        // HTTP/1.x: serial, never gated.
        assert_eq!(gate.opened(7, 0).len(), 0);
        assert_eq!(gate.enter(7, &one), Admit::Free);
        assert_eq!(gate.opened(7, 0).len(), 0, "nothing dialing");

        // A cancelled pilot hands on; a shared failure fails the waiters.
        assert_eq!(gate.enter(9, &one), Admit::Pilot);
        assert_eq!(gate.enter(9, &two), Admit::Held);
        assert_eq!(gate.enter(9, &three), Admit::Held);
        match gate.ended(9, Some(&NetError::Cancelled)) {
            Ended::Pilot(next) => assert!(Arc::ptr_eq(&next, &two)),
            _ => panic!("expected a next pilot"),
        }
        match gate.ended(9, Some(&NetError::Dns("x".into()))) {
            Ended::Fail(w) => assert_eq!(w.len(), 1),
            _ => panic!("expected the waiters to fail"),
        }
        assert!(matches!(gate.ended(9, None), Ended::None));
        assert_eq!(gate.enter(9, &one), Admit::Pilot);
        assert!(matches!(gate.ended(9, None), Ended::Fail(w) if w.is_empty()));
        assert!(!shared(&NetError::Invalid("x".into())));
        assert!(format!("{gate:?}").starts_with("Dials"));
    }

    #[test]
    fn dial_gate_forgets_oldest_known() {
        let d: Dials<u32> = Dials::default();
        let t = Arc::new(0);
        for o in 0..=KNOWN_MAX as u64 {
            assert_eq!(d.enter(o, &t), Admit::Pilot);
            assert_eq!(d.opened(o, wh::WINHTTP_PROTOCOL_FLAG_HTTP3).len(), 0);
        }
        assert_eq!(d.enter(0, &t), Admit::Pilot, "the oldest was forgotten");
        assert_eq!(d.enter(KNOWN_MAX as u64, &t), Admit::Warm);
    }
}
