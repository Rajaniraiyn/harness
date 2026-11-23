//! HTTP/1.1 idle socket ownership.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    task::{Wake, Waker},
    time::{Duration, Instant},
};

use super::{conn::Wire, lock, socket::ResultSlot};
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
pub(super) struct Pool(Mutex<HashMap<Key, Vec<Idle>>>);

impl Pool {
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
