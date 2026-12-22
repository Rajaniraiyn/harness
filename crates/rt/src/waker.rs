//! [`AtomicWaker`]: one waker slot that a single registrant fills and any
//! thread wakes, lock-free (the classic `futures` algorithm, written against
//! [`crate::loom`] so the models check it).
//!
//! The state word is a tiny lock: `REGISTERING` is held by the (single)
//! registrant while it swaps the slot, `WAKING` by a waker while it takes
//! it. A wake that finds the registrant inside leaves `WAKING` set; the
//! registrant sees it on release and wakes the new waker itself, so no wake
//! is lost. Wakers are always woken and dropped outside the lock (their code
//! may register again).

use std::fmt;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
use std::task::Waker;

use crate::loom::{AtomicUsize, UnsafeCell, spin_loop};

const WAITING: usize = 0;
const REGISTERING: usize = 0b01;
const WAKING: usize = 0b10;

/// A waker slot: [`register`](Self::register) from one task at a time,
/// [`wake`](Self::wake) / [`take`](Self::take) from anywhere.
pub struct AtomicWaker {
    state: AtomicUsize,
    waker: UnsafeCell<Option<Waker>>,
}

// SAFETY: the slot is only touched by whoever holds the state "lock"
// (REGISTERING or WAKING, acquired by CAS / fetch_or), and `Waker` is Send + Sync.
unsafe impl Send for AtomicWaker {}
// SAFETY: as above.
unsafe impl Sync for AtomicWaker {}

impl Default for AtomicWaker {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomicWaker {
    /// An empty slot.
    pub fn new() -> Self {
        Self {
            state: AtomicUsize::new(WAITING),
            waker: UnsafeCell::new(None),
        }
    }

    /// Store `waker` (unless it would wake the same task as the stored one).
    /// A concurrent [`wake`](Self::wake) is never lost: it either takes this
    /// waker or makes this call wake it.
    pub fn register(&self, waker: &Waker) {
        match self
            .state
            .compare_exchange(WAITING, REGISTERING, Acquire, Acquire)
        {
            Ok(_) => {
                // SAFETY: REGISTERING held: exclusive access to the slot.
                let old = self.waker.with_mut(|slot| unsafe {
                    match &mut *slot {
                        Some(w) if w.will_wake(waker) => None,
                        slot => slot.replace(waker.clone()),
                    }
                });
                if self
                    .state
                    .compare_exchange(REGISTERING, WAITING, AcqRel, Acquire)
                    .is_ok()
                {
                    drop(old);
                } else {
                    {
                        // A wake arrived meanwhile (state REGISTERING | WAKING):
                        // it could not take the slot, so we wake for it.
                        // SAFETY: still the lock holder (only we clear REGISTERING).
                        let new = self.waker.with_mut(|slot| unsafe { (*slot).take() });
                        self.state.swap(WAITING, AcqRel);
                        drop(old);
                        if let Some(w) = new {
                            w.wake();
                        }
                    }
                }
            }
            // A wake holds the slot right now: it may have missed this
            // waker, so wake it directly (the task polls again).
            Err(WAKING) => {
                spin_loop();
                waker.wake_by_ref();
            }
            // Concurrent registration (one registrant is the contract): drop it.
            Err(_) => {}
        }
    }

    /// Take the stored waker out, if no registration is in progress.
    pub fn take(&self) -> Option<Waker> {
        match self.state.fetch_or(WAKING, AcqRel) {
            WAITING => {
                // SAFETY: WAKING acquired from WAITING: exclusive access.
                let w = self.waker.with_mut(|slot| unsafe { (*slot).take() });
                self.state.fetch_and(!WAKING, Release);
                w
            }
            // A registrant holds the lock and will see WAKING; or another
            // waker is taking it already.
            _ => None,
        }
    }

    /// Wake the stored waker, if any.
    pub fn wake(&self) {
        if let Some(w) = self.take() {
            w.wake();
        }
    }
}

impl fmt::Debug for AtomicWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AtomicWaker")
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::AtomicWaker;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn register_then_wake() {
        let aw = AtomicWaker::new();
        let c = Arc::new(Count(AtomicUsize::new(0)));
        aw.register(&Waker::from(Arc::clone(&c)));
        aw.wake();
        aw.wake();
        assert_eq!(c.0.load(Ordering::SeqCst), 1, "one wake per registration");
        assert!(aw.take().is_none(), "slot empty");
        assert_eq!(Arc::strong_count(&c), 1, "waker released");
    }

    #[test]
    fn same_task_is_not_recloned() {
        let aw = AtomicWaker::new();
        let c = Arc::new(Count(AtomicUsize::new(0)));
        let w = Waker::from(Arc::clone(&c));
        aw.register(&w);
        aw.register(&w);
        assert_eq!(Arc::strong_count(&c), 3, "one stored copy (c, w, slot)");
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::AtomicWaker;
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::atomic::Ordering::SeqCst;
    use std::task::{Wake, Waker};

    struct Flag(AtomicUsize);
    impl Wake for Flag {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, SeqCst);
        }
    }

    /// A wake racing a registration is never lost: after both, either the
    /// registrant sees the flag on re-check, or its waker was woken.
    #[test]
    fn loom_atomic_waker_no_lost_wake() {
        loom::model(|| {
            let aw = Arc::new(AtomicWaker::new());
            let ready = Arc::new(AtomicBool::new(false));
            let (aw2, ready2) = (Arc::clone(&aw), Arc::clone(&ready));
            let t = loom::thread::spawn(move || {
                ready2.store(true, SeqCst);
                aw2.wake();
            });
            let flag = std::sync::Arc::new(Flag(AtomicUsize::new(0)));
            aw.register(&Waker::from(std::sync::Arc::clone(&flag)));
            let seen = ready.load(SeqCst);
            t.join().unwrap();
            assert!(seen || flag.0.load(SeqCst) == 1, "wake lost");
        });
    }
}
