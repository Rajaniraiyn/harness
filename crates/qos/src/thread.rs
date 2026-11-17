//! Per-thread QoS state + `std::thread` integration.

use std::cell::Cell;
use std::io;
use std::marker::PhantomData;
use std::rc::Rc;
use std::thread::{Builder, JoinHandle, Scope, ScopedJoinHandle};

use crate::class::Qos;
use crate::platform;

thread_local! {
    /// Last class applied successfully; `None` = unknown (inherited / failed).
    static CURRENT: Cell<Option<Qos>> = const { Cell::new(None) };
}

/// Apply `qos` to the calling thread.
///
/// No-op if `qos` is already the last applied class. On error the thread's
/// state is reported as unknown ([`current`] returns `None`).
pub fn set_current(qos: Qos) -> io::Result<()> {
    let prev = CURRENT.get();
    if prev == Some(qos) {
        return Ok(());
    }
    let res = platform::apply(prev, qos);
    CURRENT.set(res.is_ok().then_some(qos));
    res
}

/// Last class successfully applied by this crate on the calling thread, or
/// `None` if never set here (inherited from the OS / creator) or the last
/// attempt failed.
#[inline]
pub fn current() -> Option<Qos> {
    CURRENT.get()
}

/// Apply `qos` (best-effort) until the guard drops, then restore the previous
/// class — or [`Qos::Default`] if it was unknown.
pub fn scoped(qos: Qos) -> QosGuard {
    let previous = CURRENT.get();
    let _ = set_current(qos);
    QosGuard {
        previous,
        _not_send: PhantomData,
    }
}

/// Restores the previous QoS on drop. `!Send`: QoS is per-thread.
#[derive(Debug)]
#[must_use = "if unused, the QoS class is immediately restored"]
pub struct QosGuard {
    previous: Option<Qos>,
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for QosGuard {
    fn drop(&mut self) {
        let _ = set_current(self.previous.unwrap_or_default());
    }
}

/// Spawn threads that start with a [`Qos`].
pub trait BuilderExt {
    fn qos(self, qos: Qos) -> QosBuilder;
}

impl BuilderExt for Builder {
    #[inline]
    fn qos(self, qos: Qos) -> QosBuilder {
        QosBuilder { inner: self, qos }
    }
}

/// [`Builder`] with a configured [`Qos`] (applied best-effort on the new thread).
#[derive(Debug)]
pub struct QosBuilder {
    inner: Builder,
    qos: Qos,
}

impl QosBuilder {
    #[inline]
    pub fn name(mut self, name: String) -> Self {
        self.inner = self.inner.name(name);
        self
    }

    #[inline]
    pub fn stack_size(mut self, size: usize) -> Self {
        self.inner = self.inner.stack_size(size);
        self
    }

    #[inline]
    pub fn qos(mut self, qos: Qos) -> Self {
        self.qos = qos;
        self
    }

    pub fn spawn<F, T>(self, f: F) -> io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let qos = self.qos;
        self.inner.spawn(move || {
            let _ = set_current(qos);
            f()
        })
    }

    pub fn spawn_scoped<'scope, 'env, F, T>(
        self,
        scope: &'scope Scope<'scope, 'env>,
        f: F,
    ) -> io::Result<ScopedJoinHandle<'scope, T>>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        let qos = self.qos;
        self.inner.spawn_scoped(scope, move || {
            let _ = set_current(qos);
            f()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unknown_and_tracks() {
        std::thread::spawn(|| {
            assert_eq!(current(), None);
            // Lowering is permitted unprivileged on every backend.
            set_current(Qos::Utility).unwrap();
            assert_eq!(current(), Some(Qos::Utility));
            set_current(Qos::Utility).unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn guard_restores() {
        std::thread::spawn(|| {
            {
                let _g = scoped(Qos::Background);
                assert_eq!(current(), Some(Qos::Background));
            }
            // Unknown → Default on restore (may fail unprivileged on Linux).
            assert!(matches!(current(), Some(Qos::Default) | None));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn builder_applies() {
        let q = Builder::new()
            .qos(Qos::Utility)
            .spawn(current)
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(q, Some(Qos::Utility));
    }

    #[cfg(windows)]
    #[test]
    fn windows_background_roundtrip() {
        std::thread::spawn(|| {
            for q in [
                Qos::Background,
                Qos::Default,
                Qos::Background,
                Qos::UserInitiated,
            ] {
                set_current(q).unwrap();
            }
            set_current(Qos::Default).unwrap();
        })
        .join()
        .unwrap();
    }
}
