//! OS park / unpark (internal seam; one impl per backend).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Wake, Waker};

/// Blocks the current thread until [`unpark`](Park::unpark). Spurious returns allowed.
pub(crate) trait Park: Send + Sync {
    fn park(&self);
    fn unpark(&self);
}

/// Waker that unparks a [`Park`] (one allocation: the `Arc<ParkWaker>`).
pub(crate) struct ParkWaker<P>(pub P);

impl<P: Park + 'static> ParkWaker<P> {
    pub fn new(park: P) -> (Arc<Self>, Waker) {
        let this = Arc::new(Self(park));
        let waker = Waker::from(Arc::clone(&this));
        (this, waker)
    }
}

impl<P: Park + 'static> Wake for ParkWaker<P> {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Shared 32-bit notify word (futex / `WaitOnAddress` size): 0 = idle, 1 = notified.
#[derive(Debug, Default)]
pub(crate) struct NotifyState {
    pub state: AtomicU32,
}

impl NotifyState {
    pub const IDLE: u32 = 0;
    pub const NOTIFIED: u32 = 1;

    #[inline]
    pub fn take_notification(&self) -> bool {
        self.state.swap(Self::IDLE, Ordering::Acquire) == Self::NOTIFIED
    }

    /// Returns `true` if this call transitioned idle → notified (caller must wake).
    #[inline]
    pub fn notify(&self) -> bool {
        self.state.swap(Self::NOTIFIED, Ordering::Release) == Self::IDLE
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::NotifyState;

    pub fn notify_take_roundtrip() {
        let n = NotifyState::default();
        assert!(!n.take_notification());
        assert!(n.notify());
        assert!(!n.notify());
        assert!(n.take_notification());
        assert!(!n.take_notification());
    }

    /// Model: `set` mirrors the NOTIFIED bit across arbitrary notify/take ops.
    pub fn notify_take_seq(ops: &[bool]) {
        let n = NotifyState::default();
        let mut set = false;
        for &notify in ops {
            if notify {
                let was_idle = n.notify();
                assert!(was_idle == !set);
                set = true;
            } else {
                let got = n.take_notification();
                assert!(got == set);
                set = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn notify_take_roundtrip() {
        super::checks::notify_take_roundtrip();
    }

    #[test]
    fn notify_take_mixed_seq() {
        super::checks::notify_take_seq(&[true, true, false, false, true, false]);
    }
}

#[cfg(kani)]
mod verify {
    use super::checks;

    #[kani::proof]
    fn notify_take_roundtrip() {
        checks::notify_take_roundtrip();
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn notify_take_any_seq() {
        let mut ops = [false; 8];
        for o in &mut ops {
            *o = kani::any();
        }
        checks::notify_take_seq(&ops);
    }
}
