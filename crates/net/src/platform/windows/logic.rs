//! The `WinHTTP` backend's pure decisions: error mapping, TLS failure
//! reasons, the named-proxy list, the QUIC handshake budget, the data-cost
//! reading of a connectivity hint, read sizing, the close gate's state word
//! and the HTTP/3 dial gate. No OS calls and no `windows-sys` here, so the
//! file compiles (and its tests run) on every target: the platform module
//! includes it as `#[cfg(all(test, not(windows)))] #[path = "windows/logic.rs"]`.
//! The `WinHTTP` numbers below are `winhttp.h`'s; `ffi.rs` asserts them
//! against `windows-sys` at compile time.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::url::Url;

use crate::error::{NetError, TimeoutPhase};
use crate::options::NetworkAccess;
use crate::policy::{self, CustomProxy};

// —— winhttp.h numbers ——

/// `ERROR_WINHTTP_TIMEOUT`.
pub(super) const E_TIMEOUT: u32 = 12_002;
/// `ERROR_WINHTTP_INVALID_URL`.
pub(super) const E_INVALID_URL: u32 = 12_005;
/// `ERROR_WINHTTP_UNRECOGNIZED_SCHEME`.
pub(super) const E_UNRECOGNIZED_SCHEME: u32 = 12_006;
/// `ERROR_WINHTTP_NAME_NOT_RESOLVED`.
pub(super) const E_NAME_NOT_RESOLVED: u32 = 12_007;
/// `ERROR_WINHTTP_OPERATION_CANCELLED`.
pub(super) const E_OPERATION_CANCELLED: u32 = 12_017;
/// `ERROR_WINHTTP_CANNOT_CONNECT`.
pub(super) const E_CANNOT_CONNECT: u32 = 12_029;
/// `ERROR_WINHTTP_CONNECTION_ERROR`.
pub(super) const E_CONNECTION_ERROR: u32 = 12_030;
/// `ERROR_WINHTTP_SECURE_CERT_DATE_INVALID`.
pub(super) const E_SECURE_CERT_DATE_INVALID: u32 = 12_037;
/// `ERROR_WINHTTP_SECURE_CERT_CN_INVALID`.
pub(super) const E_SECURE_CERT_CN_INVALID: u32 = 12_038;
/// `ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED`.
pub(super) const E_CLIENT_AUTH_CERT_NEEDED: u32 = 12_044;
/// `ERROR_WINHTTP_SECURE_INVALID_CA`.
pub(super) const E_SECURE_INVALID_CA: u32 = 12_045;
/// `ERROR_WINHTTP_SECURE_CERT_REV_FAILED`.
pub(super) const E_SECURE_CERT_REV_FAILED: u32 = 12_057;
/// `ERROR_WINHTTP_INVALID_SERVER_RESPONSE`.
pub(super) const E_INVALID_SERVER_RESPONSE: u32 = 12_152;
/// `ERROR_WINHTTP_REDIRECT_FAILED`.
pub(super) const E_REDIRECT_FAILED: u32 = 12_156;
/// `ERROR_WINHTTP_SECURE_CHANNEL_ERROR`.
pub(super) const E_SECURE_CHANNEL_ERROR: u32 = 12_157;
/// `ERROR_WINHTTP_SECURE_INVALID_CERT`.
pub(super) const E_SECURE_INVALID_CERT: u32 = 12_169;
/// `ERROR_WINHTTP_SECURE_CERT_REVOKED`.
pub(super) const E_SECURE_CERT_REVOKED: u32 = 12_170;
/// `ERROR_WINHTTP_SECURE_FAILURE`.
pub(super) const E_SECURE_FAILURE: u32 = 12_175;
/// `ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE`.
pub(super) const E_SECURE_CERT_WRONG_USAGE: u32 = 12_179;
/// `ERROR_WINHTTP_HEADER_COUNT_EXCEEDED`.
pub(super) const E_HEADER_COUNT_EXCEEDED: u32 = 12_181;
/// `ERROR_WINHTTP_HEADER_SIZE_OVERFLOW`.
pub(super) const E_HEADER_SIZE_OVERFLOW: u32 = 12_182;
/// `ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW`.
pub(super) const E_CHUNKED_HEADER_SIZE_OVERFLOW: u32 = 12_183;
/// `ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW`.
pub(super) const E_RESPONSE_DRAIN_OVERFLOW: u32 = 12_184;
/// `ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY`.
pub(super) const E_CLIENT_AUTH_CERT_NEEDED_PROXY: u32 = 12_187;
/// `ERROR_WINHTTP_SECURE_FAILURE_PROXY`.
pub(super) const E_SECURE_FAILURE_PROXY: u32 = 12_188;

/// `WinHTTP`'s own error range (`WINHTTP_ERROR_BASE` … `WINHTTP_ERROR_LAST`).
const WINHTTP_ERRORS: std::ops::RangeInclusive<u32> = 12_000..=12_200;

/// `API_RECEIVE_RESPONSE` … `API_SEND_REQUEST` (`WINHTTP_ASYNC_RESULT::dwResult`).
pub(super) const API_RECEIVE_RESPONSE: u32 = 1;
/// `API_QUERY_DATA_AVAILABLE`.
pub(super) const API_QUERY_DATA_AVAILABLE: u32 = 2;
/// `API_READ_DATA`.
pub(super) const API_READ_DATA: u32 = 3;
/// `API_WRITE_DATA`.
pub(super) const API_WRITE_DATA: u32 = 4;
/// `API_SEND_REQUEST`.
pub(super) const API_SEND_REQUEST: u32 = 5;

/// `WINHTTP_PROTOCOL_FLAG_HTTP2`.
pub(super) const PROTOCOL_HTTP2: u32 = 0x1;
/// `WINHTTP_PROTOCOL_FLAG_HTTP3`.
pub(super) const PROTOCOL_HTTP3: u32 = 0x2;

/// `WINHTTP_CALLBACK_STATUS_FLAG_*` of a `SECURE_FAILURE`, with the reason
/// each one reports (in this order).
pub(super) const SECURE_FAILURE_REASONS: [(u32, &str); 8] = [
    (0x1, "revocation check failed"),
    (0x2, "invalid certificate"),
    (0x4, "certificate revoked"),
    (0x8, "untrusted certificate authority"),
    (0x10, "certificate name mismatch"),
    (0x20, "certificate expired or not yet valid"),
    (0x40, "certificate not valid for server auth"),
    (0x8000_0000, "secure channel error"),
];

// —— errors ——

/// Win32 / `WinHTTP` error code → [`NetError`]. `api` names the failing call
/// (and decides the timeout phase: see [`timeout_phase`]).
pub(super) fn map_error(api: &'static str, code: u32) -> NetError {
    match code {
        E_TIMEOUT => NetError::timeout(timeout_phase(api)),
        E_OPERATION_CANCELLED => NetError::Cancelled,
        E_NAME_NOT_RESOLVED => NetError::Dns(format!("{api}: host name not resolved")),
        E_CANNOT_CONNECT | E_CONNECTION_ERROR => {
            NetError::Connect(format!("{api}: connection failed (WinHTTP {code})"))
        }
        E_SECURE_FAILURE
        | E_SECURE_FAILURE_PROXY
        | E_SECURE_CHANNEL_ERROR
        | E_SECURE_INVALID_CA
        | E_SECURE_INVALID_CERT
        | E_SECURE_CERT_CN_INVALID
        | E_SECURE_CERT_DATE_INVALID
        | E_SECURE_CERT_REVOKED
        | E_SECURE_CERT_REV_FAILED
        | E_SECURE_CERT_WRONG_USAGE => {
            NetError::Tls(format!("{api}: TLS failure (WinHTTP {code})"))
        }
        E_CLIENT_AUTH_CERT_NEEDED | E_CLIENT_AUTH_CERT_NEEDED_PROXY => {
            NetError::Tls(format!("{api}: server requires a client certificate"))
        }
        E_INVALID_URL | E_UNRECOGNIZED_SCHEME => {
            NetError::Invalid(format!("{api}: invalid URL (WinHTTP {code})"))
        }
        // The automatic redirect limit ran out (or a hop broke the policy).
        E_REDIRECT_FAILED => NetError::TooManyRedirects,
        E_INVALID_SERVER_RESPONSE
        | E_HEADER_SIZE_OVERFLOW
        | E_HEADER_COUNT_EXCEEDED
        | E_CHUNKED_HEADER_SIZE_OVERFLOW
        | E_RESPONSE_DRAIN_OVERFLOW => {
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
        API_RECEIVE_RESPONSE => "WinHttpReceiveResponse",
        API_QUERY_DATA_AVAILABLE => "WinHttpQueryDataAvailable",
        API_READ_DATA => "WinHttpReadData",
        API_WRITE_DATA => "WinHttpWriteData",
        API_SEND_REQUEST => "WinHttpSendRequest",
        _ => "WinHTTP request",
    }
}

/// A `SECURE_FAILURE`'s flags → [`NetError::Tls`] naming every reason.
pub(super) fn secure_failure_flags(flags: u32) -> NetError {
    let mut msg = String::new();
    for (_, why) in SECURE_FAILURE_REASONS
        .iter()
        .filter(|(bit, _)| flags & bit != 0)
    {
        if !msg.is_empty() {
            msg.push_str(", ");
        }
        msg.push_str(why);
    }
    if msg.is_empty() {
        msg = format!("secure failure (flags {flags:#x})");
    }
    NetError::Tls(msg)
}

/// How a connection closed or reset before the response head shows
/// ([`policy::resend`]'s "lost"): `OPERATION_CANCELLED` is `WinHTTP`
/// aborting requests queued on the dying connection (our own cancel marks
/// the transfer done first, so it never resends).
pub(super) const fn lost_before_response(code: u32) -> bool {
    matches!(
        code,
        E_CONNECTION_ERROR | E_INVALID_SERVER_RESPONSE | E_OPERATION_CANCELLED
    )
}

// —— session ——

/// `WinHTTP`'s named-proxy list, routed as [`CustomProxy::for_target`]
/// does: a bare entry serves both schemes, so an `https`-only proxy is
/// named for `https` (plain `http` goes direct, as on every other OS), and
/// an `http`-only one serves `https` too. `None`: no proxy at all.
pub(super) fn proxy_list(c: &CustomProxy) -> Option<String> {
    Some(match (&c.http, &c.https) {
        (Some(h), Some(s)) if h != s => format!("http={h};https={s}"),
        (Some(p), _) => p.to_string(),
        (None, Some(s)) => format!("https={s}"),
        (None, None) => return None,
    })
}

/// How long one QUIC handshake may take before a request falls back to
/// TCP: a quarter of the connect deadline, at most 2 s (a round trip and a
/// retransmit or two). `WinHTTP` keeps no memory of a failed one; the
/// Alt-Svc penalty bounds that to once per penalty.
pub(super) fn quic_handshake_budget(connect: Duration) -> Duration {
    (connect / 4).min(Duration::from_secs(2))
}

/// Millisecond timeout for `WinHttpSetTimeouts`; `None` → `0`, `WinHTTP`'s
/// "infinite". A zero duration would read as infinite: clamped to 1 ms.
pub(super) fn timeout_ms(t: Option<Duration>) -> i32 {
    t.map_or(0, |t| t.as_millis().clamp(1, i32::MAX as u128) as i32)
}

/// `NL_NETWORK_CONNECTIVITY_HINT` (netioapi.h).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ConnectivityHint {
    /// `NL_NETWORK_CONNECTIVITY_LEVEL_HINT` (unused).
    pub(super) level: i32,
    /// `NL_NETWORK_CONNECTIVITY_COST_HINT`: 0 unknown, 1 unrestricted,
    /// 2 fixed, 3 variable.
    pub(super) cost: i32,
    /// `ApproachingDataLimit` (a `BOOLEAN`).
    pub(super) approaching_data_limit: u8,
    /// `OverDataLimit`.
    pub(super) over_data_limit: u8,
    /// `Roaming`.
    pub(super) roaming: u8,
}

/// Cost of the network `hint` describes: metered (fixed / variable cost)
/// or roaming is expensive; near or over its data limit is constrained.
pub(super) fn cost(hint: ConnectivityHint) -> NetworkAccess {
    NetworkAccess {
        expensive: matches!(hint.cost, 2 | 3) || hint.roaming != 0,
        constrained: hint.approaching_data_limit != 0 || hint.over_data_limit != 0,
    }
}

/// [`NetworkAccess::deny`] for an optional hint (`None`: the OS has no
/// opinion, so nothing is known to cost anything).
pub(super) fn denied(
    access: NetworkAccess,
    hint: Option<ConnectivityHint>,
) -> Option<&'static str> {
    let unknown = NetworkAccess {
        expensive: false,
        constrained: false,
    };
    access.deny(hint.map_or(unknown, cost))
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
        let mut s = self.0.load(Ordering::Relaxed);
        loop {
            if s & CLOSING != 0 {
                return false;
            }
            match self
                .0
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => s = now,
            }
        }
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
        let known = if protocol & PROTOCOL_HTTP3 != 0 {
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
            map_error("WinHttpSendRequest", E_TIMEOUT),
            NetError::timeout(TimeoutPhase::Connect)
        );
        assert_eq!(
            map_error("WinHttpReadData", E_TIMEOUT),
            NetError::timeout(TimeoutPhase::Idle)
        );
        assert_eq!(map_error("x", E_OPERATION_CANCELLED), NetError::Cancelled);
        assert_eq!(
            map_error("x", E_REDIRECT_FAILED),
            NetError::TooManyRedirects
        );
        assert!(matches!(
            map_error("x", E_NAME_NOT_RESOLVED),
            NetError::Dns(_)
        ));
        assert!(matches!(
            map_error("x", E_CANNOT_CONNECT),
            NetError::Connect(_)
        ));
        assert!(matches!(
            map_error("x", E_CONNECTION_ERROR),
            NetError::Connect(_)
        ));
        for tls in [
            E_SECURE_FAILURE,
            E_SECURE_FAILURE_PROXY,
            E_SECURE_CHANNEL_ERROR,
            E_SECURE_INVALID_CA,
            E_SECURE_INVALID_CERT,
            E_SECURE_CERT_CN_INVALID,
            E_SECURE_CERT_DATE_INVALID,
            E_SECURE_CERT_REVOKED,
            E_SECURE_CERT_REV_FAILED,
            E_SECURE_CERT_WRONG_USAGE,
            E_CLIENT_AUTH_CERT_NEEDED,
            E_CLIENT_AUTH_CERT_NEEDED_PROXY,
        ] {
            assert!(matches!(map_error("x", tls), NetError::Tls(_)), "{tls}");
        }
        for bad in [E_INVALID_URL, E_UNRECOGNIZED_SCHEME] {
            assert!(matches!(map_error("x", bad), NetError::Invalid(_)));
        }
        for proto in [
            E_INVALID_SERVER_RESPONSE,
            E_HEADER_SIZE_OVERFLOW,
            E_HEADER_COUNT_EXCEEDED,
            E_CHUNKED_HEADER_SIZE_OVERFLOW,
            E_RESPONSE_DRAIN_OVERFLOW,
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
        assert_eq!(api_name(API_RECEIVE_RESPONSE), "WinHttpReceiveResponse");
        assert_eq!(
            api_name(API_QUERY_DATA_AVAILABLE),
            "WinHttpQueryDataAvailable"
        );
        assert_eq!(api_name(API_READ_DATA), "WinHttpReadData");
        assert_eq!(api_name(API_WRITE_DATA), "WinHttpWriteData");
        assert_eq!(api_name(API_SEND_REQUEST), "WinHttpSendRequest");
        assert_eq!(api_name(99), "WinHTTP request");
        // An async send timeout is a connect timeout.
        assert_eq!(
            map_error(api_name(API_SEND_REQUEST), E_TIMEOUT),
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
        assert!(lost_before_response(E_CONNECTION_ERROR));
        assert!(lost_before_response(E_INVALID_SERVER_RESPONSE));
        assert!(lost_before_response(E_OPERATION_CANCELLED));
        assert!(!lost_before_response(E_TIMEOUT));
        assert!(!lost_before_response(E_CANNOT_CONNECT));
    }

    /// The named-proxy list routes each scheme as `CustomProxy::for_target`
    /// does on every other backend.
    #[test]
    fn named_proxy_list_matches_for_target() {
        let p = |http: Option<&str>, https: Option<&str>| {
            proxy_list(&CustomProxy {
                http: http.map(|h| h.parse().unwrap()),
                https: https.map(|h| h.parse().unwrap()),
                bypass: Vec::new(),
            })
        };
        assert_eq!(
            p(Some("h:1"), Some("s:2")).as_deref(),
            Some("http=h:1;https=s:2")
        );
        assert_eq!(p(Some("h:1"), Some("h:1")).as_deref(), Some("h:1"));
        assert_eq!(
            p(Some("h:1"), None).as_deref(),
            Some("h:1"),
            "https falls back to http"
        );
        assert_eq!(
            p(None, Some("s:2")).as_deref(),
            Some("https=s:2"),
            "http goes direct"
        );
        assert_eq!(p(None, None), None);
    }

    #[test]
    fn quic_budget_and_timeouts() {
        assert_eq!(
            quic_handshake_budget(Duration::from_secs(60)),
            Duration::from_secs(2)
        );
        assert_eq!(
            quic_handshake_budget(Duration::from_secs(4)),
            Duration::from_secs(1)
        );
        assert_eq!(timeout_ms(None), 0, "infinite");
        assert_eq!(timeout_ms(Some(Duration::ZERO)), 1, "zero is not infinite");
        assert_eq!(timeout_ms(Some(Duration::from_millis(1500))), 1500);
        assert_eq!(timeout_ms(Some(Duration::from_secs(u64::MAX))), i32::MAX);
    }

    #[test]
    fn data_cost_policy() {
        let unmetered = ConnectivityHint {
            cost: 1,
            ..ConnectivityHint::default()
        };
        let metered = ConnectivityHint {
            cost: 3,
            ..unmetered
        };
        let roaming = ConnectivityHint {
            roaming: 1,
            ..unmetered
        };
        let near_limit = ConnectivityHint {
            approaching_data_limit: 1,
            ..metered
        };
        let deny_all = NetworkAccess {
            expensive: false,
            constrained: false,
        };
        let background = NetworkAccess {
            expensive: true,
            constrained: false,
        };
        assert_eq!(denied(deny_all, Some(unmetered)), None);
        assert_eq!(denied(deny_all, None), None, "no hint: nothing known");
        assert!(denied(deny_all, Some(metered)).is_some());
        assert!(denied(deny_all, Some(roaming)).is_some());
        assert_eq!(
            denied(background, Some(metered)),
            None,
            "metered is not constrained"
        );
        assert!(denied(background, Some(near_limit)).is_some());
        let all = NetworkAccess {
            expensive: true,
            constrained: true,
        };
        assert!(all.all());
        assert_eq!(denied(all, Some(near_limit)), None);
        assert_eq!(
            cost(ConnectivityHint {
                over_data_limit: 1,
                ..unmetered
            }),
            NetworkAccess {
                expensive: false,
                constrained: true
            }
        );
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
        let sent = gate.opened(7, PROTOCOL_HTTP3);
        assert_eq!(sent.len(), 1);
        assert!(Arc::ptr_eq(&sent[0], &two));
        assert_eq!(gate.enter(7, &three), Admit::Warm);
        gate.cooled(7);
        assert_eq!(gate.enter(7, &three), Admit::Pilot, "cold again");
        // TCP answered: waiters go, the origin stays cold.
        assert_eq!(gate.enter(7, &one), Admit::Held);
        assert_eq!(gate.opened(7, PROTOCOL_HTTP2).len(), 1);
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
            assert_eq!(d.opened(o, PROTOCOL_HTTP3).len(), 0);
        }
        assert_eq!(d.enter(0, &t), Admit::Pilot, "the oldest was forgotten");
        assert_eq!(d.enter(KNOWN_MAX as u64, &t), Admit::Warm);
    }
}
