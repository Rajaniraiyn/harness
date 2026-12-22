//! A change signal for the world: the terminal and the servers bump it
//! whenever something observable happens, and scripted actors (the typist)
//! wait on it with a virtual-time limit instead of polling.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// Generation counter plus the wakers of those waiting for the next one.
#[derive(Debug, Default)]
pub struct Notify {
    generation: AtomicU64,
    waiters: Mutex<Vec<Waker>>,
}

impl Notify {
    /// A fresh signal.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Something changed: wake every waiter.
    pub fn bump(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let waiters = std::mem::take(&mut *self.lock());
        for w in waiters {
            w.wake();
        }
    }

    /// The current generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Resolves once the generation moved past `seen`.
    pub fn changed(&self, seen: u64) -> Changed<'_> {
        Changed { notify: self, seen }
    }

    /// Wait until `cond()` holds or `max` of virtual time passed; returns
    /// whether it held.
    pub async fn until(&self, max: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = rt::now() + max;
        loop {
            let seen = self.generation();
            if cond() {
                return true;
            }
            let now = rt::now();
            if now >= deadline {
                return false;
            }
            let left = deadline.saturating_duration_since(now);
            if rt::timeout(left, self.changed(seen)).await.is_err() {
                return cond();
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Waker>> {
        self.waiters.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// See [`Notify::changed`].
#[derive(Debug)]
pub struct Changed<'a> {
    notify: &'a Notify,
    seen: u64,
}

impl Future for Changed<'_> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.notify.generation() != self.seen {
            return Poll::Ready(());
        }
        let mut w = self.notify.lock();
        if self.notify.generation() != self.seen {
            return Poll::Ready(());
        }
        if !w.iter().any(|x| x.will_wake(cx.waker())) {
            w.push(cx.waker().clone());
        }
        Poll::Pending
    }
}
