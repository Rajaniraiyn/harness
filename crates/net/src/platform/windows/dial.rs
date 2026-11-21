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
//! The first HTTP/3 request to a cold origin is the pilot and goes at once.
//! Others wait until its head is written (`REQUEST_SENT`: a connection
//! exists and `HTTP_PROTOCOL_USED` names it), then all go. From then on the
//! origin is warm: its requests go at once, no bookkeeping, until one of
//! them opens a connection itself (`CONNECTED_TO_SERVER`: the pooled one is
//! gone), which makes it cold again. An HTTP/1.x connection marks the origin
//! serial, never gated; a TCP one (the QUIC handshake budget ran out) sends
//! the waiters without HTTP/3, onto it, and leaves the origin cold. A pilot
//! with a request body opens the dial at `SENDING_REQUEST` instead (its
//! `REQUEST_SENT` waits for the response). A pilot that fails before its
//! head is written fails its waiters with its error (they would meet the
//! same origin); one cancelled, or refused for its own request, hands the
//! origin to the first waiter as the next pilot.
//!
//! Known gap: a waiter's connect deadline starts when it is sent (the total
//! deadline holds throughout).

use std::sync::{Arc, Mutex};

use windows_sys::Win32::Networking::WinHttp::WINHTTP_PROTOCOL_FLAG_HTTP3;

use super::{Origin, Session, transfer};
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::platform::Prepared;
use crate::reactor::ChunkSender;

/// A request held for its origin's dial.
struct Waiter {
    req: Prepared,
    body: ChunkSender,
    options: Arc<ClientOptions>,
}

/// A cold origin's dial in flight.
struct Entry {
    origin: Origin,
    /// Tells this dial's pilot from a later one's.
    id: u64,
    waiting: Vec<Waiter>,
}

/// What a dial learned about an origin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Known {
    /// An HTTP/3 connection is pooled.
    Warm,
    /// HTTP/1.x: nothing multiplexes.
    Serial,
}

/// Origins remembered; the oldest is forgotten first.
const KNOWN_MAX: usize = 16;

/// Per-session dial state.
#[derive(Default)]
pub(super) struct Dials {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    dials: Vec<Entry>,
    known: Vec<(Origin, Known)>,
    next: u64,
}

impl std::fmt::Debug for Dials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dials").finish_non_exhaustive()
    }
}

/// How a request went through the gate.
#[derive(Debug, Clone)]
pub(super) enum Ticket {
    /// Not gated.
    Free,
    /// Pilots dial `id` to its origin.
    Pilot(Origin, u64),
    /// Sent to a warm origin: a fresh connection cools it.
    Warm(Origin),
}

impl Dials {
    /// Admit HTTP/3 `req` to `origin`: `Some` = send it now under the
    /// ticket, `None` = held until the pilot's dial settles.
    pub(super) fn enter(
        &self,
        origin: Origin,
        req: Prepared,
        body: ChunkSender,
        options: &Arc<ClientOptions>,
    ) -> Option<(Prepared, ChunkSender, Ticket)> {
        let mut inner = crate::util::lock(&self.inner);
        if let Some((_, known)) = inner.known.iter().find(|(o, _)| *o == origin) {
            let ticket = match known {
                Known::Warm => Ticket::Warm(origin),
                Known::Serial => Ticket::Free,
            };
            return Some((req, body, ticket));
        }
        if let Some(e) = inner.dials.iter_mut().find(|e| e.origin == origin) {
            e.waiting.push(Waiter {
                req,
                body,
                options: Arc::clone(options),
            });
            return None;
        }
        let id = inner.next;
        inner.next += 1;
        inner.dials.push(Entry {
            origin: origin.clone(),
            id,
            waiting: Vec::new(),
        });
        Some((req, body, Ticket::Pilot(origin, id)))
    }

    /// Pilot `id` wrote its head on a connection of `protocol`
    /// (`WINHTTP_PROTOCOL_FLAG_*`, 0 = HTTP/1.x): release the waiters.
    pub(super) fn opened(&self, session: &Arc<Session>, origin: &Origin, id: u64, protocol: u32) {
        // QUIC was asked for but TCP answered: the waiters follow it there.
        let quic = protocol & WINHTTP_PROTOCOL_FLAG_HTTP3 != 0;
        let mut waiting = {
            let mut inner = crate::util::lock(&self.inner);
            let Some(e) = take(&mut inner.dials, origin, id) else {
                return;
            };
            if quic || protocol == 0 {
                let known = if quic { Known::Warm } else { Known::Serial };
                if inner.known.len() == KNOWN_MAX {
                    inner.known.remove(0);
                }
                inner.known.push((origin.clone(), known));
            }
            e.waiting
        };
        if !quic {
            for w in &mut waiting {
                w.req.h3 = false;
            }
        }
        // Through the gate again: now warm (or serial), or without HTTP/3.
        restart(session, waiting);
    }

    /// Pilot `id` ended before it wrote its head (`failed` = its error).
    pub(super) fn ended(
        &self,
        session: &Arc<Session>,
        origin: &Origin,
        id: u64,
        failed: Option<&NetError>,
    ) {
        let Some(e) = take(&mut crate::util::lock(&self.inner).dials, origin, id) else {
            return;
        };
        match failed.filter(|e| shared(e)) {
            Some(err) => e.waiting.into_iter().for_each(|w| w.body.fail(err.clone())),
            // The first waiter pilots a new dial; the rest wait for it.
            None => restart(session, e.waiting),
        }
    }

    /// A request to warm `origin` opened a connection: the pooled one is
    /// gone, the next request pilots again.
    pub(super) fn cooled(&self, origin: &Origin) {
        let mut inner = crate::util::lock(&self.inner);
        inner
            .known
            .retain(|(o, k)| !(*k == Known::Warm && o == origin));
    }
}

/// Start `waiting` again.
fn restart(session: &Arc<Session>, waiting: Vec<Waiter>) {
    for Waiter { req, body, options } in waiting {
        if let Err(err) = transfer::start(session, &options, req, body.clone()) {
            body.fail(err);
        }
    }
}

/// Remove dial `id` to `origin` (absent: it settled already).
fn take(dials: &mut Vec<Entry>, origin: &Origin, id: u64) -> Option<Entry> {
    let i = dials.iter().position(|e| e.id == id && e.origin == *origin)?;
    Some(dials.swap_remove(i))
}

/// A pilot's failure its waiters share: anything but its own cancellation
/// or a fault of its own request (re-dispatching on a shared one would dial
/// the origin once per waiter, in turn).
fn shared(err: &NetError) -> bool {
    !matches!(err, NetError::Cancelled | NetError::Invalid(_))
}
