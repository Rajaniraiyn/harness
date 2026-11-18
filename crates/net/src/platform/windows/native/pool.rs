//! Per-origin keep-alive pool: idle HTTP/1.1 connections (LIFO, so the
//! warmest socket is reused first) and at most one shared HTTP/2
//! connection per origin. Idle connections expire after [`IDLE_TIMEOUT`];
//! one coarse `rt` timer task sweeps while anything is idle and exits when
//! the pool empties, so an idle client holds no timer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use super::super::Origin;
use super::h2::H2Conn;
use super::stream::Conn;

/// How long an idle connection is kept (servers commonly close at 60–120 s).
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// Idle connections kept per origin.
const MAX_IDLE: usize = 32;

struct Idle {
    conn: Conn,
    since: Instant,
}

/// The shared HTTP/2 connection of an origin.
enum H2Slot {
    Ready(Arc<H2Conn>),
    /// A connection known to negotiate h2 is being opened: wait for it.
    Connecting(Vec<Waker>),
}

/// One origin's connections. Few origins per client: a linear scan over a
/// `Vec` beats hashing the host on every lookup, and costs less code.
struct Entry {
    origin: Origin,
    idle: Vec<Idle>,
    h2: Option<H2Slot>,
    /// Negotiated h2 before (later connects are coalesced).
    speaks_h2: bool,
}

#[derive(Default)]
struct State {
    origins: Vec<Entry>,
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
            });
            self.origins.len() - 1
        };
        &mut self.origins[i]
    }

    /// Forget entries with nothing left to remember.
    fn prune(&mut self) {
        self.origins
            .retain(|e| !e.idle.is_empty() || e.h2.is_some() || e.speaks_h2);
    }
}

/// What a request should use for an origin's HTTP/2.
pub(crate) enum H2Lookup {
    Conn(Arc<H2Conn>),
    /// Open the connection; others wait on the claim until it resolves.
    Claimed(Claim),
    /// Not known to speak h2: connect normally.
    Unknown,
}

/// Exclusive right to open an origin's HTTP/2 connection; released (and
/// the waiters woken) on drop if no connection was installed.
pub(crate) struct Claim {
    pool: Arc<Pool>,
    origin: Origin,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let waiters = {
            let mut s = self.pool.lock();
            match s.find(&self.origin).map(|e| &mut e.h2) {
                Some(slot @ Some(H2Slot::Connecting(_))) => match slot.take() {
                    Some(H2Slot::Connecting(w)) => w,
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            }
        };
        waiters.into_iter().for_each(Waker::wake);
    }
}

#[derive(Default)]
pub(crate) struct Pool {
    state: Mutex<State>,
    sweeping: AtomicBool,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool").finish_non_exhaustive()
    }
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Most recently parked live connection for `origin`.
    pub(crate) fn take(&self, origin: &Origin) -> Option<Conn> {
        let now = Instant::now();
        let mut dead = Vec::new();
        let found = {
            let mut s = self.lock();
            let list = &mut s.find(origin)?.idle;
            let mut found = None;
            while let Some(idle) = list.pop() {
                if now.duration_since(idle.since) < IDLE_TIMEOUT && !idle.conn.is_stale() {
                    found = Some(idle.conn);
                    break;
                }
                dead.push(idle.conn);
            }
            found
        };
        drop(dead); // sockets close outside the lock
        found
    }

    /// Park a reusable connection.
    pub(crate) fn put(self: &Arc<Self>, origin: &Origin, conn: Conn) {
        let evicted = {
            let mut s = self.lock();
            let list = &mut s.entry(origin).idle;
            let evicted = (list.len() >= MAX_IDLE).then(|| list.remove(0));
            list.push(Idle {
                conn,
                since: Instant::now(),
            });
            evicted
        };
        drop(evicted);
        self.ensure_sweeper();
    }

    /// The live HTTP/2 connection for `origin`, a claim to open it, or
    /// `Unknown`; waits while another request is opening it.
    pub(crate) fn poll_h2(self: &Arc<Self>, origin: &Origin, cx: &Context<'_>) -> Poll<H2Lookup> {
        let mut s = self.lock();
        let Some(e) = s.find(origin) else {
            return Poll::Ready(H2Lookup::Unknown);
        };
        match &mut e.h2 {
            Some(H2Slot::Ready(c)) if c.is_open() => {
                return Poll::Ready(H2Lookup::Conn(Arc::clone(c)));
            }
            Some(H2Slot::Connecting(w)) => {
                if !w.iter().any(|x| x.will_wake(cx.waker())) {
                    w.push(cx.waker().clone());
                }
                return Poll::Pending;
            }
            _ => {}
        }
        if !e.speaks_h2 {
            e.h2 = None;
            return Poll::Ready(H2Lookup::Unknown);
        }
        e.h2 = Some(H2Slot::Connecting(Vec::new()));
        Poll::Ready(H2Lookup::Claimed(Claim {
            pool: Arc::clone(self),
            origin: origin.clone(),
        }))
    }

    /// Share a new HTTP/2 connection (waking requests waiting for it).
    pub(crate) fn put_h2(self: &Arc<Self>, origin: &Origin, conn: &Arc<H2Conn>) {
        let waiters = {
            let mut s = self.lock();
            let e = s.entry(origin);
            e.speaks_h2 = true;
            match e.h2.replace(H2Slot::Ready(Arc::clone(conn))) {
                Some(H2Slot::Connecting(w)) => w,
                _ => Vec::new(),
            }
        };
        waiters.into_iter().for_each(Waker::wake);
        self.ensure_sweeper();
    }

    fn ensure_sweeper(self: &Arc<Self>) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let pool = Arc::downgrade(self);
        drop(rt::spawn(sweep(pool)));
    }

    /// Drop expired idle connections; `true` while anything is left.
    fn sweep_once(&self) -> bool {
        let now = Instant::now();
        let mut dead = Vec::new();
        let left = {
            let mut s = self.lock();
            for e in &mut s.origins {
                let (keep, old): (Vec<_>, Vec<_>) = std::mem::take(&mut e.idle)
                    .into_iter()
                    .partition(|i| now.duration_since(i.since) < IDLE_TIMEOUT);
                dead.extend(old);
                e.idle = keep;
                if let Some(H2Slot::Ready(c)) = &e.h2
                    && (!c.is_open() || c.idle_expired(now))
                {
                    c.close();
                    e.h2 = None;
                }
            }
            s.prune();
            s.origins
                .iter()
                .any(|e| !e.idle.is_empty() || e.h2.is_some())
        };
        drop(dead);
        left
    }
}

async fn sweep(pool: Weak<Pool>) {
    loop {
        rt::sleep(IDLE_TIMEOUT / 2).await;
        let Some(p) = pool.upgrade() else { return };
        if !p.sweep_once() {
            p.sweeping.store(false, Ordering::Release);
            // A put that raced the reset found `sweeping` still set: recheck.
            if p.sweep_once() && !p.sweeping.swap(true, Ordering::AcqRel) {
                continue;
            }
            return;
        }
    }
}
