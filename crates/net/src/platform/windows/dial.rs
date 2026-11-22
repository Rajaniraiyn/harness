//! One QUIC dial per origin at a time: HTTP/3 requests that find a dial to
//! their origin in flight wait for it, then share the connection.
//!
//! `WinHTTP` multiplexes HTTP/3 requests on an established connection, but
//! every request that starts while none exists dials its own (measured
//! against one origin with raw `WinHTTP` as with this crate: 64 concurrent
//! first requests opened 45-64 QUIC connections; one warm request first, 1;
//! `MAX_CONNS_PER_SERVER`, `DISABLE_STREAM_QUEUE` and
//! `FIRST_AVAILABLE_CONNECTION` change neither). Chromium coalesces the same
//! way: requests bind to a pending QUIC session.
//!
//! HTTP/2 is not gated: the same race opens one TCP connection per request,
//! but `WinHTTP` serves 64-way concurrency faster over those than over one
//! (measured: 35k vs 21-32k ops/s, more CPU per request on one), and costs
//! only memory for it.
//!
//! The first HTTP/3 request to a cold origin is the pilot and is sent at
//! once. Others are opened but not sent until its head is written
//! (`REQUEST_SENT`: a connection exists and `HTTP_PROTOCOL_USED` names it),
//! then all are sent. From then on the origin is warm: its requests go at
//! once, no bookkeeping, until one of them opens a connection itself
//! (`CONNECTED_TO_SERVER`: the pooled one is gone), which makes it cold
//! again. An HTTP/1.x connection marks the origin serial, never gated; a
//! TCP one (the QUIC handshake budget ran out) sends the waiters without
//! HTTP/3, onto it, and leaves the origin cold. A pilot with a request body
//! opens the dial at `SENDING_REQUEST` instead (its `REQUEST_SENT` waits for
//! the response). A pilot that fails before its head is written fails its
//! waiters with its error (they would meet the same origin); one cancelled,
//! or refused for its own request, hands the origin to the first waiter as
//! the next pilot. A waiter's connect deadline starts when it is sent; one
//! that ends while held leaves the queue at once, so a stalled pilot keeps
//! no cancelled request (its body, its handle) alive.
//!
//! Origins are told apart by a 64-bit hash of host and port (a collision
//! only shares a gate).

use std::sync::{Arc, Mutex};

use http::Uri;
use windows_sys::Win32::Networking::WinHttp::WINHTTP_PROTOCOL_FLAG_HTTP3;

use super::transfer::Transfer;
use crate::error::NetError;

/// What the gate knows of an origin.
enum State {
    /// Its pilot is dialing; these requests wait for it.
    Dialing(Vec<Arc<Transfer>>),
    /// An HTTP/3 connection is pooled.
    Warm,
    /// HTTP/1.x: nothing multiplexes.
    Serial,
}

/// Origins remembered beside those dialing; the oldest is forgotten first.
const KNOWN_MAX: usize = 16;

/// Per-session dial state: (origin, state).
#[derive(Default)]
pub(super) struct Dials {
    inner: Mutex<Vec<(u64, State)>>,
}

impl std::fmt::Debug for Dials {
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

/// The gate key of an `https` URL (FNV-1a over the lowercased host and
/// the port); `None` for anything else: HTTP/3 is `https` only, and a
/// cleartext request must never share an `https` origin's pilot.
pub(super) fn origin_key(uri: &Uri) -> Option<u64> {
    let o = crate::policy::Origin::of(uri).filter(|o| o.secure)?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let host = o.host.bytes().map(|b| b.to_ascii_lowercase());
    for b in host.chain(o.port.to_le_bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    Some(h)
}

impl Dials {
    /// Admit `t`, an HTTP/3 request to `origin` opened but not sent.
    pub(super) fn enter(&self, origin: u64, t: &Arc<Transfer>) -> Admit {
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
    pub(super) fn opened(&self, origin: u64, protocol: u32) -> Vec<Arc<Transfer>> {
        let known = if protocol & WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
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
    pub(super) fn ended(&self, origin: u64, failed: Option<&NetError>) -> Ended {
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
    pub(super) fn withdraw(&self, origin: u64, t: &Transfer) {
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

/// What a pilot's early end leaves to do.
pub(super) enum Ended {
    None,
    /// Fail these with the pilot's error (none: no waiters).
    Fail(Vec<Arc<Transfer>>),
    /// Send this one as the next pilot.
    Pilot(Arc<Transfer>),
}

/// Where `origin` is dialing.
fn dialing(inner: &[(u64, State)], origin: u64) -> Option<usize> {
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
    /// Only `https` origins are gated, one key per origin.
    #[test]
    fn keys_are_https_origins() {
        let key = |u: &str| super::origin_key(&u.parse().unwrap());
        assert_eq!(
            key("http://a.example:443/"),
            None,
            "cleartext is never gated"
        );
        assert_eq!(key("https://A.example/x"), key("https://a.example:443/y"));
        assert_ne!(key("https://a.example/"), key("https://a.example:8443/"));
    }
}
