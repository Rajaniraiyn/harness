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

use std::collections::VecDeque;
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
    /// The proxy a plain-http request to `origin` is forwarded through
    /// (`None`: direct, a tunnel, or TLS): per-URL PAC can route two URLs
    /// of one origin differently, and a reused connection must be on the
    /// hop selected for its request.
    via: Option<Origin>,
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
    /// Requests waiting for the h2 connection being opened (all go on
    /// once it is decided).
    waiting: Waiters,
    /// Requests waiting at the cap, first come first served: a freed slot
    /// or a parked connection wakes one, not all (one of them could take
    /// it); a woken one that goes away passes the turn on ([`Wait`]).
    queue: VecDeque<Waker>,
}

impl Entry {
    /// Nothing open, parked, awaited or worth remembering.
    fn is_empty(&self) -> bool {
        self.open == 0
            && self.idle.is_empty()
            && self.h2.is_none()
            && self.waiting.is_empty()
            && self.queue.is_empty()
    }
}

#[derive(Default)]
struct State {
    origins: Vec<Entry>,
    /// The idle watcher's waker (`Some` while it runs).
    watcher: Option<Waker>,
}

impl State {
    fn find(&mut self, origin: &Origin, via: Option<&Origin>) -> Option<&mut Entry> {
        self.origins
            .iter_mut()
            .find(|e| e.origin == *origin && e.via.as_ref() == via)
    }

    fn entry(&mut self, origin: &Origin, via: Option<&Origin>) -> &mut Entry {
        let i = if let Some(i) = self
            .origins
            .iter()
            .position(|e| e.origin == *origin && e.via.as_ref() == via)
        {
            i
        } else {
            self.origins.push(Entry {
                origin: origin.clone(),
                via: via.cloned(),
                idle: Vec::new(),
                h2: None,
                speaks_h2: false,
                speaks_h1: false,
                h1_only: false,
                open: 0,
                waiting: Waiters::default(),
                queue: VecDeque::new(),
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
    via: Option<Origin>,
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
        let (next, waiting) = {
            let mut s = pool.lock();
            let Some(e) = s.find(&self.origin, self.via.as_ref()) else {
                return;
            };
            e.open = e.open.saturating_sub(1);
            if matches!(&e.h2, Some(H2Slot::Ready(c)) if !c.is_open()) {
                e.h2 = None;
            }
            let w = (e.queue.pop_front(), e.waiting.take());
            s.prune();
            w
        };
        // One slot: one request may take it.
        if let Some(w) = next {
            w.wake();
        }
        waiting.wake();
    }
}

/// A request's wait for a connection ([`Pool::poll_get`]): dropped while
/// pending (cancelled), it leaves the queue and passes on a turn it was
/// given and did not take, so no slot waits for a request that is gone.
pub(crate) struct Wait<'a> {
    pool: &'a Arc<Pool>,
    origin: &'a Origin,
    via: Option<&'a Origin>,
    waker: Option<Waker>,
}

impl<'a> Wait<'a> {
    pub(crate) fn new(pool: &'a Arc<Pool>, origin: &'a Origin, via: Option<&'a Origin>) -> Self {
        Self {
            pool,
            origin,
            via,
            waker: None,
        }
    }

    pub(crate) fn poll(&mut self, best: Alpn, cx: &Context<'_>) -> Poll<Lookup> {
        let r = self.pool.poll_get(self.origin, self.via, best, cx);
        self.waker = r.is_pending().then(|| cx.waker().clone());
        r
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.waker.take() {
            self.pool.leave(self.origin, self.via, &w);
        }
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
        if let Some(e) = self.pool.lock().find(&self.origin, None) {
            e.speaks_h1 = true;
            e.speaks_h2 = false;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let waiting = {
            let mut s = self.pool.lock();
            match s.find(&self.origin, None) {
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
        via: Option<&Origin>,
        best: Alpn,
        cx: &Context<'_>,
    ) -> Poll<Lookup> {
        let (now, network) = (Instant::now(), crate::network::current());
        let mut dead = Vec::new();
        let mut dialing = false;
        let got = {
            let mut s = self.lock();
            let e = s.entry(origin, via);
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
                    dialing = true;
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
                            via: via.cloned(),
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
                    if !e.queue.iter().any(|w| w.will_wake(cx.waker())) {
                        e.queue.push_back(cx.waker().clone());
                    }
                    Poll::Pending
                }
            }
        };
        drop(dead); // sockets close (and leases release) outside the lock
        if dialing {
            // A pooled connection depends on the network: watch it (the
            // first call registers OS notifications: not under the lock).
            crate::platform::watch_network();
        }
        got
    }

    /// A request waiting at `origin`'s cap went away: out of the queue, and
    /// a turn it was given (it is no longer queued) goes to the next one.
    fn leave(&self, origin: &Origin, via: Option<&Origin>, waker: &Waker) {
        let next = {
            let mut s = self.lock();
            let Some(e) = s.find(origin, via) else {
                return;
            };
            let queued = e.queue.len();
            e.queue.retain(|w| !w.will_wake(waker));
            if e.queue.len() < queued {
                return;
            }
            e.queue.pop_front()
        };
        if let Some(w) = next {
            w.wake();
        }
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
            // Keyed by the hop it forwards through (`via` of its lookup).
            let e = s.entry(origin, conn.forward.as_ref());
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
            let waiting = (e.queue.pop_front(), e.waiting.take());
            // The watcher's first scan registers everything parked.
            let spawn = watcher.is_none();
            if spawn {
                s.watcher = Some(Waker::noop().clone());
            }
            (spawn, waiting)
        };
        drop(dead);
        // One parked connection: one queued request may take it.
        if let Some(w) = waiting.0 {
            w.wake();
        }
        waiting.1.wake();
        if spawn {
            drop(rt::spawn(watch(Arc::downgrade(self))));
        }
    }

    /// Share a new HTTP/2 connection (waking requests waiting for it).
    pub(crate) fn put_h2(&self, origin: &Origin, conn: &Arc<H2Conn>) {
        let waiting = {
            let mut s = self.lock();
            let e = s.entry(origin, None);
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
        let e = s.entry(origin, None);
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
        pool.poll_get(&origin(), None, Alpn::H2, &Context::from_waker(Waker::noop()))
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

    /// A waker that counts its wakes.
    fn counter() -> (Arc<std::sync::atomic::AtomicUsize>, Waker) {
        struct Count(Arc<std::sync::atomic::AtomicUsize>);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (Arc::clone(&n), Waker::from(Arc::new(Count(n))))
    }

    /// At the cap, a freed slot wakes one waiter, first come first served
    /// (not all of them); one that goes away after its turn came passes it
    /// on, one that goes away before leaves the queue.
    #[test]
    fn a_freed_slot_wakes_one_waiter() {
        let pool = Arc::new(Pool::new(NonZeroUsize::new(1)));
        let slot = open(pool.poll_get(&origin(), None, Alpn::Http1, &Context::from_waker(Waker::noop())));
        let o = origin();
        let wakers: Vec<_> = (0..3).map(|_| counter()).collect();
        let mut waits: Vec<_> = wakers.iter().map(|_| Wait::new(&pool, &o, None)).collect();
        for (w, (_, waker)) in waits.iter_mut().zip(&wakers) {
            assert!(w.poll(Alpn::Http1, &Context::from_waker(waker)).is_pending());
        }
        let woken = || wakers.iter().map(|(n, _)| n.load(std::sync::atomic::Ordering::SeqCst)).collect::<Vec<_>>();
        drop(slot);
        assert_eq!(woken(), [1, 0, 0], "the first one only");
        // It goes away without taking the slot: the next one gets the turn.
        drop(waits.remove(0));
        assert_eq!(woken(), [1, 1, 0]);
        // The last one leaves before its turn: nobody else is woken.
        drop(waits.pop());
        assert_eq!(woken(), [1, 1, 0]);
        assert!(matches!(waits[0].poll(Alpn::Http1, &Context::from_waker(Waker::noop())), Poll::Ready(Lookup::Open(_))));
    }

    /// Two plain-http URLs of one origin that per-URL PAC routes through
    /// different proxies never share a connection: a parked one is reused
    /// only for a request selected onto its hop.
    #[test]
    fn a_connection_is_reused_only_on_its_hop() {
        let plain = Origin {
            secure: false,
            host: "example.test".into(),
            port: 80,
        };
        let proxy = |h: &str| Origin {
            secure: false,
            host: h.into(),
            port: 8080,
        };
        let (a, b) = (proxy("proxy-a.test"), proxy("proxy-b.test"));
        let (listener, port) = crate::platform::windows::tests::listen();
        let pool = Arc::new(Pool::new(None));
        let get = |via: Option<&Origin>| pool.poll_get(&plain, via, Alpn::Http1, &Context::from_waker(Waker::noop()));
        rt::run(async {
            let o = open(get(Some(&a)));
            let sock = super::super::tcp::connect("127.0.0.1", port).await.expect("connect");
            let _peer = listener.accept().expect("accept");
            let mut conn = Conn::plain(sock);
            conn.lease = Some(o.lease);
            conn.forward = Some(a.clone());
            pool.put(&plain, conn);
            assert!(matches!(get(Some(&b)), Poll::Ready(Lookup::Open(_))), "another hop: its own connection");
            assert!(matches!(get(None), Poll::Ready(Lookup::Open(_))), "direct: its own connection");
            assert!(matches!(get(Some(&a)), Poll::Ready(Lookup::Idle(_))), "its hop: reused");
        });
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
