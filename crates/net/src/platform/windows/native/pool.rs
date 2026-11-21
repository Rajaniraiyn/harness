//! Per-origin connections: idle HTTP/1.1 ones (LIFO, so the warmest socket
//! is reused first), at most one shared HTTP/2 one, and the cap
//! [`ClientOptions::max_connections_per_host`]: every open connection holds
//! a [`Lease`] of its origin (idle ones included, as in `WinHTTP`), and a
//! request at the cap waits for an idle connection or a released lease.
//!
//! Parked connections cost no wakeups: one watcher task, alive only while
//! something is parked, waits on their sockets' read readiness (a FIN, RST
//! or unsolicited byte evicts the connection at once) and on one timer for
//! the oldest entry's [`IDLE_TIMEOUT`]. HTTP/2 connections expire on their
//! own (their driver owns the socket). Dropping the pool (the client)
//! closes its HTTP/2 connections.
//!
//! Every connection is stamped with the [`crate::network`] generation its
//! connect began on (in its [`Lease`]): one from an earlier generation is
//! never reused or parked, and the watcher closes the parked ones as soon
//! as the generation advances (HTTP/2 drivers retire theirs alike). The
//! OS signals behind it are registered by the first connection.
//!
//! [`ClientOptions::max_connections_per_host`]: crate::ClientOptions::max_connections_per_host

use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use super::super::Origin;
use super::Timer;
use super::h2::H2Conn;
use super::stream::Conn;
use super::tls::Alpn;
use crate::util::Waiters;

/// How long an idle connection is kept (servers commonly close at 60–120 s).
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Idle connections kept per origin. A burst wider than this closes the
/// excess on release and reconnects them on the next burst: at 32, 64-way
/// concurrent requests capped at ~11k/s (TCP + TLS setup per request); at
/// 128, 62k/s plaintext and 55k/s TLS, with private memory unchanged. Idle
/// connections still expire after [`IDLE_TIMEOUT`].
const MAX_IDLE: usize = 128;
/// Origins remembered while nothing of theirs is open (what they speak).
const MAX_ORIGINS: usize = 64;

struct Idle {
    conn: Conn,
    since: Instant,
}

/// The shared HTTP/2 connection of an origin.
enum H2Slot {
    Ready(Arc<H2Conn>),
    /// A connection known to negotiate h2 is being opened: wait for it.
    Connecting,
}

/// One origin's connections. Few origins per client: a linear scan over a
/// `Vec` beats hashing the host on every lookup, and costs less code.
struct Entry {
    origin: Origin,
    idle: Vec<Idle>,
    h2: Option<H2Slot>,
    /// Negotiated h2 before.
    speaks_h2: bool,
    /// Answered an h2 offer with HTTP/1.1 before: requests dial their own
    /// connections at once. Until an origin is known either way, its
    /// first dial decides for every request that arrives meanwhile.
    speaks_h1: bool,
    /// Needs HTTP/1.1 (connection-bound Windows authentication).
    h1_only: bool,
    /// Leases out: open connections, idle ones included.
    open: usize,
    /// Requests waiting at the cap or for the h2 connection being opened.
    waiting: Waiters,
}

impl Entry {
    /// Nothing open, parked, awaited or worth remembering.
    fn is_empty(&self) -> bool {
        self.open == 0 && self.idle.is_empty() && self.h2.is_none() && self.waiting.is_empty()
    }
}

#[derive(Default)]
struct State {
    origins: Vec<Entry>,
    /// The idle watcher's waker (`Some` while it runs).
    watcher: Option<Waker>,
}

impl State {
    fn find(&mut self, origin: &Origin) -> Option<&mut Entry> {
        self.origins.iter_mut().find(|e| e.origin == *origin)
    }

    fn entry(&mut self, origin: &Origin) -> &mut Entry {
        let i = if let Some(i) = self.origins.iter().position(|e| e.origin == *origin) {
            i
        } else {
            self.origins.push(Entry {
                origin: origin.clone(),
                idle: Vec::new(),
                h2: None,
                speaks_h2: false,
                speaks_h1: false,
                h1_only: false,
                open: 0,
                waiting: Waiters::default(),
            });
            self.origins.len() - 1
        };
        &mut self.origins[i]
    }

    /// Forget entries with nothing left to remember, and the oldest idle
    /// knowledge past [`MAX_ORIGINS`].
    fn prune(&mut self) {
        self.origins
            .retain(|e| !e.is_empty() || e.speaks_h2 || e.speaks_h1 || e.h1_only);
        let mut excess = self.origins.len().saturating_sub(MAX_ORIGINS);
        self.origins.retain(|e| {
            let drop = excess > 0 && e.is_empty();
            excess -= usize::from(drop);
            !drop
        });
    }
}

/// What a request gets for an origin.
#[expect(
    clippy::large_enum_variant,
    reason = "returned once per request; boxing would allocate per request"
)]
pub(crate) enum Lookup {
    H2(Arc<H2Conn>),
    /// A parked HTTP/1.1 connection.
    Idle(Conn),
    /// Room for a new connection.
    Open(Open),
}

/// Room for one new connection.
pub(crate) struct Open {
    pub(crate) lease: Lease,
    /// Set when this connect opens the origin's HTTP/2 connection for
    /// everyone (others wait until it resolves).
    pub(crate) claim: Option<Claim>,
    /// The best protocol to offer in ALPN.
    pub(crate) offer: Alpn,
}

/// One open connection of an origin, released on drop (the connection's).
pub(crate) struct Lease {
    pool: Weak<Pool>,
    origin: Origin,
    /// [`crate::network::current`] when the connect began.
    network: u64,
}

impl Lease {
    /// The network generation its connection was opened on.
    pub(crate) fn network(&self) -> u64 {
        self.network
    }
}

/// `conn` was opened on network generation `network`.
fn opened_on(conn: &Conn, network: u64) -> bool {
    conn.lease.as_ref().is_some_and(|l| l.network == network)
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let waiting = {
            let mut s = pool.lock();
            let Some(e) = s.find(&self.origin) else {
                return;
            };
            e.open = e.open.saturating_sub(1);
            if matches!(&e.h2, Some(H2Slot::Ready(c)) if !c.is_open()) {
                e.h2 = None;
            }
            let w = e.waiting.take();
            s.prune();
            w
        };
        waiting.wake();
    }
}

/// Exclusive right to open an origin's HTTP/2 connection; released (and
/// the waiters woken) on drop if no connection was installed.
pub(crate) struct Claim {
    pool: Arc<Pool>,
    origin: Origin,
}

impl Claim {
    /// The dial negotiated HTTP/1.1: the origin is known to (waiters, and
    /// later requests, open their own connections).
    pub(crate) fn speaks_h1(self) {
        if let Some(e) = self.pool.lock().find(&self.origin) {
            e.speaks_h1 = true;
            e.speaks_h2 = false;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let waiting = {
            let mut s = self.pool.lock();
            match s.find(&self.origin) {
                Some(e) if matches!(e.h2, Some(H2Slot::Connecting)) => {
                    e.h2 = None;
                    e.waiting.take()
                }
                _ => return,
            }
        };
        waiting.wake();
    }
}

pub(crate) struct Pool {
    state: Mutex<State>,
    /// Connections per origin.
    limit: usize,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool").finish_non_exhaustive()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let s = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        for e in &s.origins {
            if let Some(H2Slot::Ready(c)) = &e.h2 {
                c.close(); // GOAWAY once its streams finish; the driver then exits
            }
        }
    }
}

impl Pool {
    pub(crate) fn new(limit: Option<NonZeroUsize>) -> Self {
        Self {
            state: Mutex::default(),
            limit: limit.map_or(usize::MAX, NonZeroUsize::get),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crate::util::lock(&self.state)
    }

    /// The origin's live HTTP/2 connection (`best` = [`Alpn::H2`]: the
    /// request may use one), its newest live idle connection, or room for
    /// a new one; waits at the cap and while another request opens the h2
    /// connection.
    pub(crate) fn poll_get(
        self: &Arc<Self>,
        origin: &Origin,
        best: Alpn,
        cx: &Context<'_>,
    ) -> Poll<Lookup> {
        let (now, network) = (Instant::now(), crate::network::current());
        let mut dead = Vec::new();
        let got = {
            let mut s = self.lock();
            let e = s.entry(origin);
            let h2 = best == Alpn::H2 && !e.h1_only;
            if h2 {
                match &e.h2 {
                    Some(H2Slot::Ready(c)) if c.is_open() => {
                        return Poll::Ready(Lookup::H2(Arc::clone(c)));
                    }
                    Some(H2Slot::Connecting) => {
                        e.waiting.register(cx);
                        return Poll::Pending;
                    }
                    _ => e.h2 = None,
                }
            }
            let mut got = None;
            while let Some(idle) = e.idle.pop() {
                if now.duration_since(idle.since) < IDLE_TIMEOUT
                    && opened_on(&idle.conn, network)
                    && !idle.conn.is_stale()
                {
                    got = Some(Lookup::Idle(idle.conn));
                    break;
                }
                dead.push(idle.conn);
            }
            // Dead connections still hold their leases: count them released.
            let open = e.open.saturating_sub(dead.len());
            match got {
                Some(g) => Poll::Ready(g),
                None if open < self.limit => {
                    e.open += 1;
                    crate::platform::watch_network();
                    // Requests meanwhile wait for this dial's ALPN answer
                    // unless the origin is known to answer HTTP/1.1.
                    let claim = h2 && !e.speaks_h1;
                    if claim {
                        e.h2 = Some(H2Slot::Connecting);
                    }
                    Poll::Ready(Lookup::Open(Open {
                        lease: Lease {
                            pool: Arc::downgrade(self),
                            origin: origin.clone(),
                            network,
                        },
                        claim: claim.then(|| Claim {
                            pool: Arc::clone(self),
                            origin: origin.clone(),
                        }),
                        offer: if h2 { Alpn::H2 } else { Alpn::Http1 },
                    }))
                }
                None => {
                    e.waiting.register(cx);
                    Poll::Pending
                }
            }
        };
        drop(dead); // sockets close (and leases release) outside the lock
        got
    }

    /// Park a reusable connection (closed instead if the network changed
    /// since it was opened).
    pub(crate) fn put(self: &Arc<Self>, origin: &Origin, mut conn: Conn) {
        if !opened_on(&conn, crate::network::current()) {
            return;
        }
        conn.park();
        let mut dead = Vec::new();
        let (spawn, waiting) = {
            let mut s = self.lock();
            let watcher = s.watcher.clone();
            let e = s.entry(origin);
            if e.idle.len() >= MAX_IDLE {
                dead.push(e.idle.remove(0).conn);
            }
            let closed = watcher
                .as_ref()
                .is_some_and(|w| conn.poll_closed(&mut Context::from_waker(w)));
            if closed {
                dead.push(conn);
            } else {
                e.idle.push(Idle {
                    conn,
                    since: Instant::now(),
                });
            }
            let waiting = e.waiting.take();
            // The watcher's first scan registers everything parked.
            let spawn = watcher.is_none();
            if spawn {
                s.watcher = Some(Waker::noop().clone());
            }
            (spawn, waiting)
        };
        drop(dead);
        waiting.wake();
        if spawn {
            drop(rt::spawn(watch(Arc::downgrade(self))));
        }
    }

    /// Share a new HTTP/2 connection (waking requests waiting for it).
    pub(crate) fn put_h2(&self, origin: &Origin, conn: &Arc<H2Conn>) {
        let waiting = {
            let mut s = self.lock();
            let e = s.entry(origin);
            e.speaks_h2 = true;
            e.speaks_h1 = false;
            e.h2 = Some(H2Slot::Ready(Arc::clone(conn)));
            e.waiting.take()
        };
        waiting.wake();
    }

    /// `origin` needs HTTP/1.1 from now on; its HTTP/2 connection (if any)
    /// closes once its streams finish.
    pub(crate) fn require_h1(&self, origin: &Origin) {
        let mut s = self.lock();
        let e = s.entry(origin);
        e.h1_only = true;
        e.speaks_h2 = false;
        if let Some(H2Slot::Ready(c)) = e.h2.take() {
            c.close();
        }
    }

    /// Parked connections, and whether the watcher runs (tests).
    #[cfg(test)]
    pub(crate) fn parked(&self) -> (usize, bool) {
        let s = self.lock();
        let n = s.origins.iter().map(|e| e.idle.len()).sum();
        (n, s.watcher.is_some())
    }

    /// Pretend the network changed since the parked connections opened (tests).
    #[cfg(test)]
    pub(crate) fn age_parked(&self) {
        for e in &mut self.lock().origins {
            for i in &mut e.idle {
                if let Some(l) = &mut i.conn.lease {
                    l.network = l.network.wrapping_sub(1);
                }
            }
        }
    }

    /// Evict closed and expired idle connections, (re)registering the
    /// rest with `cx`; the oldest one's expiry while any is left.
    fn scan(&self, cx: &mut Context<'_>) -> Option<Instant> {
        let (now, network) = (Instant::now(), crate::network::current());
        let mut dead = Vec::new();
        let next = {
            let mut s = self.lock();
            if !s.watcher.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                s.watcher = Some(cx.waker().clone());
            }
            let mut next: Option<Instant> = None;
            for e in &mut s.origins {
                dead.extend(e.idle.extract_if(.., |i| {
                    now.duration_since(i.since) >= IDLE_TIMEOUT
                        || !opened_on(&i.conn, network)
                        || i.conn.poll_closed(cx)
                }));
                // Oldest first: the front expires first.
                if let Some(i) = e.idle.first() {
                    let t = i.since + IDLE_TIMEOUT;
                    next = Some(next.map_or(t, |n| n.min(t)));
                }
            }
            if next.is_none() {
                s.watcher = None;
            }
            next
        };
        drop(dead);
        next
    }
}

/// The idle watcher: runs while anything is parked, woken only by a parked
/// socket's readiness, the oldest expiry or a network change. Holds the
/// pool weakly.
async fn watch(pool: Weak<Pool>) {
    let mut timer = Timer::default();
    let mut change = crate::network::OnChange::default();
    poll_fn(|cx| {
        loop {
            change.register(cx);
            let Some(at) = pool.upgrade().and_then(|p| p.scan(cx)) else {
                return Poll::Ready(());
            };
            timer.reset(at);
            if !timer.poll_expired(cx) {
                return Poll::Pending;
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin {
            secure: true,
            host: "example.test".into(),
            port: 443,
        }
    }

    fn get(pool: &Arc<Pool>) -> Poll<Lookup> {
        pool.poll_get(&origin(), Alpn::H2, &Context::from_waker(Waker::noop()))
    }

    fn open(p: Poll<Lookup>) -> Open {
        match p {
            Poll::Ready(Lookup::Open(o)) => o,
            _ => panic!("expected room for a new connection"),
        }
    }

    /// A cold origin's first h2-offering dial holds the others until its
    /// ALPN answer; an HTTP/1.1 answer lets them (and later ones) dial.
    #[test]
    fn cold_dials_wait_for_the_first_alpn() {
        let pool = Arc::new(Pool::new(None));
        let first = open(get(&pool));
        assert!(first.claim.is_some(), "unknown origin: the first dial decides");
        assert!(get(&pool).is_pending(), "the rest wait for it");
        first.claim.expect("claim").speaks_h1();
        let second = open(get(&pool));
        assert!(second.claim.is_none(), "known HTTP/1.1: no waiting");
        assert!(open(get(&pool)).claim.is_none());
    }

    /// A failed first dial releases the waiters; the next one decides.
    #[test]
    fn failed_cold_dial_hands_over() {
        let pool = Arc::new(Pool::new(None));
        let first = open(get(&pool));
        assert!(get(&pool).is_pending());
        drop(first.claim);
        assert!(open(get(&pool)).claim.is_some());
    }
}
