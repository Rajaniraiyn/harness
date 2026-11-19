//! The process-wide network generation (Chromium's socket-pool group
//! generation): it advances whenever the default network may have changed,
//! and state measured or opened on an earlier one is void.
//!
//! Users: HTTP/3 penalties (`altsvc`) and, on the native Winsock stack,
//! pooled connections (parked HTTP/1.1 ones close, HTTP/2 ones take no new
//! streams; a connection is stamped with the generation its connect began
//! on, so a late return is rejected by one comparison).
//!
//! Signals, each registered lazily by the first state that depends on the
//! network and costing no wakeup while nothing changes:
//! - Windows: a unicast address added / removed
//!   (`NotifyUnicastIpAddressChange`) or a resume from sleep
//!   (`PowerRegisterSuspendResumeNotification`).
//! - Linux: a new curl connection whose local address differs from the
//!   previous one of its family.
//! - Apple / Android: none needed (`CFNetwork` / `HttpEngine` own both
//!   penalties and pools).

use std::sync::atomic::{AtomicU64, Ordering};

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current generation.
#[inline]
pub(crate) fn current() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// The default network may have changed (a backend's signal, see the
/// module docs); wakes the tasks watching for it.
#[cfg(any(windows, all(target_os = "linux", not(target_os = "android"))))]
pub(crate) fn changed() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    #[cfg(all(windows, feature = "winsock-transport"))]
    watch::wake();
}

#[cfg(all(windows, feature = "winsock-transport"))]
pub(crate) use watch::OnChange;

#[cfg(all(windows, feature = "winsock-transport"))]
mod watch {
    use std::sync::Mutex;
    use std::task::{Context, Waker};

    use crate::util::{Waiters, lock};

    /// Tasks holding network-bound state (the pool's idle watcher, HTTP/2
    /// drivers), woken once per change. Each deregisters when it ends.
    static WAITERS: Mutex<Waiters> = Mutex::new(Waiters::new());

    pub(super) fn wake() {
        let w = lock(&WAITERS).take();
        w.wake();
    }

    /// A task's registration for the next change: re-armed by
    /// [`Self::register`] after each one, removed on drop.
    #[derive(Debug, Default)]
    pub(crate) struct OnChange(Option<(Waker, u64)>);

    impl OnChange {
        /// Wake `cx`'s task on the next change. Call before reading
        /// [`super::current`], so no change falls between the two.
        pub(crate) fn register(&mut self, cx: &Context<'_>) {
            let now = super::current();
            if self
                .0
                .as_ref()
                .is_some_and(|(w, g)| *g == now && w.will_wake(cx.waker()))
            {
                return;
            }
            let mut waiters = lock(&WAITERS);
            if let Some((old, _)) = &self.0 {
                waiters.remove(old);
            }
            waiters.register(cx);
            self.0 = Some((cx.waker().clone(), now));
        }
    }

    impl Drop for OnChange {
        fn drop(&mut self) {
            if let Some((w, _)) = &self.0 {
                lock(&WAITERS).remove(w);
            }
        }
    }
}
