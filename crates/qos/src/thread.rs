//! std::thread integration — Builder / Thread / Scope extensions.

use std::io;
use std::marker::PhantomData;
use std::rc::Rc;
use std::thread::{self, Builder, JoinHandle, Scope, ScopedJoinHandle, Thread};

use crate::class::Qos;
use crate::platform;

thread_local! {
    static CURRENT_QOS: std::cell::Cell<Qos> = const { std::cell::Cell::new(Qos::Default) };
}

/// Extension methods for [`Thread`] (current thread only).
pub trait ThreadExt {
    fn qos(&self) -> Qos;
    fn set_qos(&self, qos: Qos);
    fn try_set_qos(&self, qos: Qos) -> io::Result<()>;
    fn with_qos(&self, qos: Qos) -> QosGuard;
}

impl ThreadExt for Thread {
    #[inline]
    fn qos(&self) -> Qos {
        assert_current(self);
        CURRENT_QOS.get()
    }

    #[inline]
    fn set_qos(&self, qos: Qos) {
        let _ = self.try_set_qos(qos);
    }

    #[inline]
    fn try_set_qos(&self, qos: Qos) -> io::Result<()> {
        assert_current(self);
        set_current(qos)
    }

    #[inline]
    fn with_qos(&self, qos: Qos) -> QosGuard {
        let previous = self.qos();
        let _ = set_current(qos);
        QosGuard {
            previous,
            _not_send: PhantomData,
        }
    }
}

#[inline]
fn assert_current(thread: &Thread) {
    assert_eq!(
        thread.id(),
        thread::current().id(),
        "QoS methods can only be used on the current thread"
    );
}

/// Extension methods for [`Builder`].
pub trait BuilderExt {
    fn qos(self, qos: Qos) -> QosBuilder;
}

impl BuilderExt for Builder {
    #[inline]
    fn qos(self, qos: Qos) -> QosBuilder {
        QosBuilder { inner: self, qos }
    }
}

/// [`Builder`] with a configured [`Qos`].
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

    #[inline]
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

    #[inline]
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

/// Extension methods for [`Scope`].
pub trait ScopeExt<'scope, 'env> {
    fn spawn_qos<F, T>(&'scope self, qos: Qos, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope;
}

impl<'scope, 'env> ScopeExt<'scope, 'env> for Scope<'scope, 'env> {
    #[inline]
    fn spawn_qos<F, T>(&'scope self, qos: Qos, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        self.spawn(move || {
            let _ = set_current(qos);
            f()
        })
    }
}

/// Restores the previous requested QoS on drop (`!Send`).
#[derive(Debug)]
#[must_use = "if unused, the QoS class is immediately restored"]
pub struct QosGuard {
    previous: Qos,
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for QosGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = set_current(self.previous);
    }
}

#[inline]
fn set_current(qos: Qos) -> io::Result<()> {
    CURRENT_QOS.with(|cell| {
        if cell.get() == qos {
            return Ok(());
        }
        platform::apply(qos)?;
        cell.set(qos);
        Ok(())
    })
}
