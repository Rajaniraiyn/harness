//! Connection ownership: idle HTTP/1.1 sockets, and the one HTTP/2 connection per origin.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

use super::{conn::Wire, h2, lock, socket::ResultSlot};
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

/// Origins whose HTTP/2 state is remembered; a long-lived client over many hosts sheds the
/// dead and the HTTP/1.1-only ones first.
const MAX_SLOTS: usize = 64;

#[derive(Default)]
pub(super) struct Pool(
    Mutex<HashMap<Key, Vec<Idle>>>,
    Mutex<HashMap<Key, Slot>>,
    AtomicU64,
);

/// What is known of an origin's HTTP/2.
enum Slot {
    /// A connection (maybe dead by now: checked on lookup).
    Ready(h2::Conn),
    /// A dial that offered HTTP/2 is under way (its claim has this number): requests wait for
    /// what it negotiates.
    Connecting(u64, Vec<Waker>),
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
    number: u64,
    settled: bool,
}

impl Claim {
    pub(super) fn ready(mut self, conn: &h2::Conn) {
        self.settled = true;
        self.pool
            .settle(&self.key, self.number, Some(Slot::Ready(conn.clone())));
    }

    pub(super) fn h1(mut self) {
        self.settled = true;
        self.pool.settle(&self.key, self.number, Some(Slot::H1));
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.settled {
            self.pool.settle(&self.key, self.number, None);
        }
    }
}

impl Pool {
    /// The origin's HTTP/2 connection, or the right to dial one, or that it speaks HTTP/1.1;
    /// `Pending` while another request's dial decides.
    pub(super) fn poll_h2(self: &Arc<Self>, key: &Key, cx: &Context<'_>) -> Poll<Lookup> {
        let mut slots = lock(&self.1);
        match slots.get_mut(key) {
            Some(Slot::Ready(conn)) if conn.is_open() => {
                return Poll::Ready(Lookup::Conn(conn.clone()));
            }
            Some(Slot::Connecting(_, waiting)) => {
                if !waiting.iter().any(|w| w.will_wake(cx.waker())) {
                    waiting.push(cx.waker().clone());
                }
                return Poll::Pending;
            }
            Some(Slot::H1) => return Poll::Ready(Lookup::H1),
            _ => {}
        }
        let number = self.2.fetch_add(1, Ordering::Relaxed);
        let mut shed: Vec<_> = if slots.len() >= MAX_SLOTS {
            slots
                .extract_if(|_, slot| match slot {
                    Slot::Ready(conn) => !conn.is_open(),
                    Slot::H1 => true,
                    Slot::Connecting(..) => false,
                })
                .map(|(_, slot)| slot)
                .collect()
        } else {
            Vec::new()
        };
        shed.extend(slots.insert(key.clone(), Slot::Connecting(number, Vec::new())));
        drop(slots);
        drop(shed);
        Poll::Ready(Lookup::Dial(Claim {
            pool: Arc::clone(self),
            key: key.clone(),
            number,
            settled: false,
        }))
    }

    /// The origin demands HTTP/1.1 (a stream of `conn` was reset with `HTTP_1_1_REQUIRED`): it
    /// counts for that connection's slot, not for a newer connection or a dial under way.
    pub(super) fn h1_only(&self, key: &Key, conn: &h2::Conn) {
        let mut slots = lock(&self.1);
        if slots
            .get(key)
            .is_none_or(|slot| matches!(slot, Slot::Ready(c) if c.same(conn)))
        {
            let old = slots.insert(key.clone(), Slot::H1);
            drop(slots);
            drop(old);
        }
    }

    /// `conn` failed a request: it is not offered again (a newer connection stays).
    pub(super) fn forget(&self, key: &Key, conn: &h2::Conn) {
        let mut slots = lock(&self.1);
        if matches!(slots.get(key), Some(Slot::Ready(c)) if c.same(conn)) {
            let old = slots.remove(key);
            drop(slots);
            drop(old);
        }
    }

    /// Records what claim `number`'s dial found (`None`: nothing) and wakes the requests that
    /// waited for it. A claim that is no longer the slot's current one changes nothing.
    fn settle(&self, key: &Key, number: u64, slot: Option<Slot>) {
        let mut slots = lock(&self.1);
        if !matches!(slots.get(key), Some(Slot::Connecting(n, _)) if *n == number) {
            return;
        }
        let old = match slot {
            Some(slot) => slots.insert(key.clone(), slot),
            None => slots.remove(key),
        };
        drop(slots);
        if let Some(Slot::Connecting(_, waiting)) = old {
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

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use super::*;

    fn key(host: &str) -> Key {
        Key::new(&format!("https://{host}/").parse().expect("url"), None)
    }

    fn poll(pool: &Arc<Pool>, key: &Key) -> Poll<Lookup> {
        pool.poll_h2(key, &Context::from_waker(Waker::noop()))
    }

    fn dial(pool: &Arc<Pool>, key: &Key) -> Claim {
        let Poll::Ready(Lookup::Dial(claim)) = poll(pool, key) else {
            panic!("a dial is due");
        };
        claim
    }

    /// One dial per origin at a time; its outcome serves the rest; a connection's failure
    /// only forgets that connection.
    #[test]
    fn the_slot_follows_the_connection_that_failed() {
        let (pool, origin) = (Arc::new(Pool::default()), key("a.test"));
        let claim = dial(&pool, &origin);
        assert!(poll(&pool, &origin).is_pending(), "a dial is under way");
        let (old, new) = (h2::Conn::detached(), h2::Conn::detached());
        claim.ready(&old);
        assert!(matches!(poll(&pool, &origin), Poll::Ready(Lookup::Conn(c)) if c.same(&old)));
        // The old connection fails; a newer one has been installed since: it stays.
        pool.forget(&origin, &old);
        dial(&pool, &origin).ready(&new);
        pool.forget(&origin, &old);
        assert!(matches!(poll(&pool, &origin), Poll::Ready(Lookup::Conn(c)) if c.same(&new)));
        // `HTTP_1_1_REQUIRED` from the old connection does not turn the newer one off.
        pool.h1_only(&origin, &old);
        assert!(matches!(poll(&pool, &origin), Poll::Ready(Lookup::Conn(_))));
        pool.h1_only(&origin, &new);
        assert!(matches!(poll(&pool, &origin), Poll::Ready(Lookup::H1)));
    }

    /// A claim that was replaced settles nothing.
    #[test]
    fn a_stale_claim_changes_nothing() {
        let (pool, origin) = (Arc::new(Pool::default()), key("a.test"));
        let stale = dial(&pool, &origin);
        lock(&pool.1).remove(&origin);
        let current = dial(&pool, &origin);
        stale.h1();
        assert!(
            poll(&pool, &origin).is_pending(),
            "still the current dial's"
        );
        current.ready(&h2::Conn::detached());
        assert!(matches!(poll(&pool, &origin), Poll::Ready(Lookup::Conn(_))));
    }

    /// Dead connections and HTTP/1.1-only origins do not pile up.
    #[test]
    fn the_map_is_bounded() {
        let pool = Arc::new(Pool::default());
        for n in 0..3 * MAX_SLOTS {
            dial(&pool, &key(&format!("h{n}.test"))).h1();
        }
        assert!(lock(&pool.1).len() <= MAX_SLOTS);
    }
}
