//! Tasks parked on one side of a `WebSocket` (pure: woken outside locks).

#![cfg_attr(
    all(target_vendor = "apple", not(test)),
    expect(dead_code, reason = "NSURLSession keeps its own waiters")
)]

use std::fmt;
use std::task::{Context, Waker};

/// Tasks parked on one side of a socket. A future that may be dropped
/// while parked joins with its own [`Slot`] ([`Self::join`] /
/// [`Self::leave`]): one entry per slot, so two futures of one task each
/// own an entry and dropping one never unregisters the other.
#[derive(Default)]
pub(crate) struct Waiters {
    list: Vec<Waker>,
    /// Bumped by every [`Self::take`]: a slot joined in an earlier epoch
    /// was taken (and woken) with it and owns no entry any more.
    epoch: u64,
}

/// A future's entry in a [`Waiters`] list.
#[derive(Debug, Default)]
pub(crate) struct Slot(Option<(Waker, u64)>);

impl Slot {
    /// Joined some list (its entry may have been taken since).
    pub(crate) fn joined(&self) -> bool {
        self.0.is_some()
    }
}

impl fmt::Debug for Waiters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waiters")
            .field("len", &self.list.len())
            .finish_non_exhaustive()
    }
}

impl Waiters {
    /// Park the future that owns `slot`: a re-poll keeps its one entry, a
    /// new waker replaces it.
    pub(crate) fn join(&mut self, cx: &Context<'_>, slot: &mut Slot) {
        let w = cx.waker();
        if let Some((mine, epoch)) = &slot.0
            && *epoch == self.epoch
        {
            if mine.will_wake(w) {
                return;
            }
            let old = mine.clone();
            self.remove_one(&old);
        }
        self.list.push(w.clone());
        slot.0 = Some((w.clone(), self.epoch));
    }

    /// The future that owns `slot` is gone: drop its entry, if it has one.
    pub(crate) fn leave(&mut self, slot: &mut Slot) {
        if let Some((mine, epoch)) = slot.0.take()
            && epoch == self.epoch
        {
            self.remove_one(&mine);
        }
    }

    fn remove_one(&mut self, w: &Waker) {
        if let Some(i) = self.list.iter().position(|r| r.will_wake(w)) {
            self.list.swap_remove(i);
        }
    }

    /// Nobody parked.
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Parked futures (tests).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }

    /// Move the waiters out (wake them after the state lock is released).
    pub(crate) fn take(&mut self) -> Woken {
        self.epoch = self.epoch.wrapping_add(1);
        Woken(std::mem::take(&mut self.list))
    }
}

/// Waiters taken from a list, to wake outside its lock.
#[must_use = "wake them"]
pub(crate) struct Woken(Vec<Waker>);

impl Woken {
    /// Wake every one.
    pub(crate) fn wake(self) {
        self.0.into_iter().for_each(Waker::wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn task() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        (Arc::clone(&count), Waker::from(count))
    }

    #[test]
    fn sibling_slots_keep_their_own_entry() {
        let (count, waker) = task();
        let cx = Context::from_waker(&waker);
        let mut w = Waiters::default();
        let (mut a, mut b) = (Slot::default(), Slot::default());
        w.join(&cx, &mut a);
        w.join(&cx, &mut b);
        w.join(&cx, &mut b);
        assert_eq!(w.len(), 2, "a re-poll keeps one entry");
        w.leave(&mut a);
        assert_eq!(w.len(), 1);
        w.take().wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 1, "the survivor is woken");
        let mut c = Slot::default();
        w.join(&cx, &mut c);
        w.leave(&mut b);
        assert_eq!(w.len(), 1, "c's entry survives b's late leave");
        w.leave(&mut c);
        assert!(w.is_empty());
    }

    #[test]
    fn a_new_waker_replaces_the_entry() {
        let (old, old_waker) = task();
        let (new, new_waker) = task();
        let mut w = Waiters::default();
        let mut slot = Slot::default();
        w.join(&Context::from_waker(&old_waker), &mut slot);
        w.join(&Context::from_waker(&new_waker), &mut slot);
        assert_eq!(w.len(), 1);
        w.take().wake();
        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        assert_eq!(new.0.load(Ordering::SeqCst), 1);
    }
}
