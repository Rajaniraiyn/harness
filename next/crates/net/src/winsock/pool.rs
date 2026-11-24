//! Connection ownership: idle HTTP/1.1 sockets, and the one HTTP/2 connection per origin.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

use super::{conn::Wire, h2, lock, route::Mode, socket::ResultSlot};
use crate::Url;

const MAX_IDLE_PER_ORIGIN: usize = 4;
const MAX_IDLE: usize = 64;
const IDLE: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(super) struct Key {
    host: String,
    port: u16,
    secure: bool,
    proxy: Option<Url>,
}

impl Key {
    pub(super) fn new(url: &Url, proxy: Option<Url>) -> Self {
        Self {
            host: url.host().to_ascii_lowercase(),
            port: url.port(),
            secure: url.scheme_is_https(),
            proxy,
        }
    }
}

struct Idle {
    wire: Wire,
    probe: ResultSlot,
    since: Instant,
}

impl Idle {
    fn usable(&self, now: Instant) -> bool {
        now.duration_since(self.since) < IDLE && !self.probe.ready()
    }
}

#[derive(Default)]
pub(super) struct Pool(Mutex<HashMap<Key, Vec<Idle>>>, Mutex<HashMap<Key, Slot>>);

/// What is known of an origin's HTTP/2.
enum Slot {
    /// A connection (maybe dead by now: checked on lookup).
    Ready(h2::Conn),
    /// A dial that offered HTTP/2 is under way: requests wait for what it negotiates.
    Connecting(Vec<Waker>),
    /// The origin chose (or demanded) HTTP/1.1: it is not offered HTTP/2 again.
    H1,
}

/// What [`Pool::poll_h2`] found for an origin.
pub(super) enum Lookup {
    Conn(h2::Conn),
    /// Nothing usable and nobody dialing: the caller dials, offering HTTP/2.
    Dial(Claim),
    H1,
}

/// The right to dial an origin offering HTTP/2. Settled with what the dial negotiated; dropped
/// unsettled (the dial failed) it lets the next request try.
pub(super) struct Claim {
    pool: Arc<Pool>,
    key: Key,
    settled: bool,
}

impl Claim {
    pub(super) fn ready(mut self, conn: &h2::Conn) {
        self.settled = true;
        self.pool.settle(&self.key, Some(Slot::Ready(conn.clone())));
    }

    pub(super) fn h1(mut self) {
        self.settled = true;
        self.pool.settle(&self.key, Some(Slot::H1));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.settled {
            self.pool.settle(&self.key, None);
        }
    }
}

impl Pool {
    /// The origin's HTTP/2 connection, or the right to dial one, or that it speaks HTTP/1.1;
    /// `Pending` while another request's dial decides. A fresh-request mode wants no connection
    /// already open (the request failed on it).
    pub(super) fn poll_h2(
        self: &Arc<Self>,
        key: &Key,
        mode: Mode,
        cx: &Context<'_>,
    ) -> Poll<Lookup> {
        let mut slots = lock(&self.1);
        match slots.get_mut(key) {
            Some(Slot::Ready(conn)) if conn.is_open() && !matches!(mode, Mode::FreshRequest) => {
                return Poll::Ready(Lookup::Conn(conn.clone()));
            }
            Some(Slot::Connecting(waiting)) => {
                if !waiting.iter().any(|w| w.will_wake(cx.waker())) {
                    waiting.push(cx.waker().clone());
                }
                return Poll::Pending;
            }
            Some(Slot::H1) => return Poll::Ready(Lookup::H1),
            _ => {}
        }
        let old = slots.insert(key.clone(), Slot::Connecting(Vec::new()));
        drop(slots);
        drop(old);
        Poll::Ready(Lookup::Dial(Claim {
            pool: Arc::clone(self),
            key: key.clone(),
            settled: false,
        }))
    }

    /// The origin demands HTTP/1.1 (a stream reset with `HTTP_1_1_REQUIRED`).
    pub(super) fn h1_only(&self, key: &Key) {
        self.settle(key, Some(Slot::H1));
    }

    /// Records what a dial found (`None`: nothing) and wakes the requests that waited for it.
    fn settle(&self, key: &Key, slot: Option<Slot>) {
        let old = {
            let mut slots = lock(&self.1);
            match slot {
                Some(slot) => slots.insert(key.clone(), slot),
                None => slots.remove(key),
            }
        };
        if let Some(Slot::Connecting(waiting)) = old {
            waiting.into_iter().for_each(Waker::wake);
        }
    }

    pub(super) fn take(&self, key: &Key) -> Option<Wire> {
        let mut stale = Vec::new();
        let mut idle = lock(&self.0);
        let conns = idle.get_mut(key)?;
        let now = Instant::now();
        let wire = loop {
            match conns.pop() {
                Some(conn) if conn.usable(now) => break Some(conn.wire),
                Some(conn) => stale.push(conn),
                None => break None,
            }
        };
        if conns.is_empty() {
            idle.remove(key);
        }
        drop(idle);
        drop(stale);
        wire
    }
    pub(super) fn park(self: &Arc<Self>, key: Key, wire: Wire) {
        let wake = Waker::from(Arc::new(Stale {
            pool: Arc::downgrade(self),
            key: key.clone(),
        }));
        let Ok(probe) = wire.probe(&wake) else { return };
        let now = Instant::now();
        let entry = Idle {
            wire,
            probe,
            since: now,
        };
        let mut expired = Vec::new();
        let mut idle = lock(&self.0);
        idle.retain(|_, conns| {
            conns
                .extract_if(.., |conn| !conn.usable(now))
                .for_each(|conn| expired.push(conn));
            !conns.is_empty()
        });
        if idle.values().map(Vec::len).sum::<usize>() < MAX_IDLE {
            let conns = idle.entry(key).or_default();
            if conns.len() < MAX_IDLE_PER_ORIGIN && entry.usable(now) {
                conns.push(entry);
            }
        }
        drop(idle);
        drop(expired);
    }
}

struct Stale {
    pool: Weak<Pool>,
    key: Key,
}

impl Wake for Stale {
    fn wake(self: Arc<Self>) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let mut stale = Vec::new();
        let mut idle = lock(&pool.0);
        if let Some(conns) = idle.get_mut(&self.key) {
            conns
                .extract_if(.., |conn| conn.probe.ready())
                .for_each(|conn| stale.push(conn));
            if conns.is_empty() {
                idle.remove(&self.key);
            }
        }
        drop(idle);
        drop(stale);
    }
}

pub(super) type Shared = Arc<Pool>;
