//! OS park / unpark.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Blocks the current thread until [`unpark`](Park::unpark) or optional timeout.
pub trait Park: Send + Sync {
    fn park(&self);
    fn park_timeout(&self, duration: Duration);
    fn unpark(&self);
}

/// Default process park primitive for this OS.
pub fn new_park() -> impl Park {
    crate::platform::OsPark::new()
}

/// Shared state token used by several backends (0 = idle, 1 = notified).
#[derive(Debug, Default)]
pub(crate) struct NotifyState {
    pub state: AtomicUsize,
}

impl NotifyState {
    pub const IDLE: usize = 0;
    pub const NOTIFIED: usize = 1;

    #[inline]
    pub fn take_notification(&self) -> bool {
        self.state.swap(Self::IDLE, Ordering::AcqRel) == Self::NOTIFIED
    }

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
