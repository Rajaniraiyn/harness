//! Concurrency primitives the loom models swap out (`--cfg loom`).
//!
//! Only the lock-free cores use this module: the task state word, the
//! [`AtomicWaker`](crate::waker::AtomicWaker), the oneshot channel and the
//! readiness word. Everything else (statics with `const` constructors, OS
//! glue) keeps `std` types: loom checks the protocols, not the plumbing.

#[cfg(loom)]
pub(crate) use loom::cell::UnsafeCell;
#[cfg(loom)]
pub(crate) use loom::hint::spin_loop;
#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize};
#[cfg(not(loom))]
pub(crate) use std::hint::spin_loop;

#[cfg(not(loom))]
pub(crate) use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize};

/// `std::cell::UnsafeCell` with loom's closure-scoped access API, so the
/// same code runs under the model (which then checks every access) and in
/// production (where the closures compile away).
#[cfg(not(loom))]
#[derive(Debug, Default)]
pub(crate) struct UnsafeCell<T>(std::cell::UnsafeCell<T>);

#[cfg(not(loom))]
impl<T> UnsafeCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(std::cell::UnsafeCell::new(value))
    }

    /// Shared access to the contents through a raw pointer.
    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(*const T) -> R) -> R {
        f(self.0.get())
    }

    /// Exclusive access to the contents through a raw pointer.
    #[inline]
    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}

/// Read-modify-write `a` with `f` until it sticks (`AcqRel`), or until `f`
/// declines (`None`). Returns the previous value either way, `Err` if
/// declined. One CAS loop for std and loom atomics alike.
macro_rules! update_fn {
    ($name:ident, $atomic:ty, $int:ty) => {
        #[inline]
        pub(crate) fn $name(
            a: &$atomic,
            mut f: impl FnMut($int) -> Option<$int>,
        ) -> Result<$int, $int> {
            use std::sync::atomic::Ordering::{AcqRel, Acquire};
            let mut cur = a.load(Acquire);
            loop {
                let Some(next) = f(cur) else { return Err(cur) };
                match a.compare_exchange_weak(cur, next, AcqRel, Acquire) {
                    Ok(prev) => return Ok(prev),
                    Err(actual) => cur = actual,
                }
            }
        }
    };
}

update_fn!(update_u32, AtomicU32, u32);
update_fn!(update_u64, AtomicU64, u64);
