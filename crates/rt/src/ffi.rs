//! Typed ownership for OS / C callback contexts.
//!
//! Replaces ad-hoc `Arc::into_raw` / `from_raw` pairs with a single lease type so
//! the invariant is named: the foreign side holds one strong reference until
//! [`ArcCtx::reclaim`] or the callback’s matching [`ArcCtx::borrow_fire`].

use std::ptr::NonNull;
use std::sync::Arc;

/// One strong `Arc<T>` leased to FFI as a `*mut c_void` (or similar).
///
/// # Safety contract
///
/// - Create with [`ArcCtx::leak`]; the pointer is valid until exactly one of
///   [`ArcCtx::reclaim`] or a callback that consumes via [`ArcCtx::from_raw`].
/// - [`ArcCtx::borrow_fire`] temporarily materializes the `Arc`, runs `f`, then
///   re-leases the same strong count (for recurring callbacks that return 1).
#[repr(transparent)]
pub(crate) struct ArcCtx<T> {
    ptr: NonNull<T>,
}

impl<T> ArcCtx<T> {
    /// Leak one strong reference; returns the raw context pointer for FFI.
    #[inline]
    pub fn leak(arc: Arc<T>) -> *mut T {
        Arc::into_raw(arc) as *mut T
    }

    /// Wrap an already-leaked pointer (e.g. from a C callback argument).
    ///
    /// # Safety
    /// `ptr` must come from [`Self::leak`] / `Arc::into_raw` for the same `T`,
    /// and must not have been reclaimed yet.
    #[inline]
    #[allow(dead_code)] // used on Windows/Android cancel paths; Apple uses borrow_fire only
    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        debug_assert!(!ptr.is_null());
        Self {
            // SAFETY: caller guarantees a live Arc allocation.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
        }
    }

    /// Consume the lease back into an `Arc` (terminal callback / cancel path).
    #[inline]
    #[allow(dead_code)] // paired with from_raw on cancel paths
    pub fn into_arc(self) -> Arc<T> {
        let ptr = self.ptr.as_ptr();
        std::mem::forget(self);
        // SAFETY: ptr was Arc::into_raw; exclusive reclaim.
        unsafe { Arc::from_raw(ptr) }
    }

    /// Alias of [`into_arc`](Self::into_arc) for drop/cancel sites.
    #[inline]
    #[allow(dead_code)]
    pub fn reclaim(self) -> Arc<T> {
        self.into_arc()
    }

    /// Recurring callback: borrow the `Arc`, invoke `f`, re-leak the same strong count.
    #[inline]
    pub unsafe fn borrow_fire(ptr: *mut T, f: impl FnOnce(&Arc<T>)) {
        // SAFETY: same as from_raw; we re-leak before returning to C.
        let arc = unsafe { Arc::from_raw(ptr) };
        f(&arc);
        let _ = Arc::into_raw(arc);
    }

}

impl<T> Drop for ArcCtx<T> {
    fn drop(&mut self) {
        // SAFETY: if Drop runs, reclaim was skipped — still own one strong ref.
        unsafe {
            drop(Arc::from_raw(self.ptr.as_ptr()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn leak_reclaim_drops_once() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct Probe;
        impl Drop for Probe {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        DROPS.store(0, Ordering::Relaxed);
        let ptr = ArcCtx::leak(Arc::new(Probe));
        // SAFETY: just leaked.
        let ctx = unsafe { ArcCtx::from_raw(ptr) };
        drop(ctx.reclaim());
        assert_eq!(DROPS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn borrow_fire_keeps_alive() {
        let ptr = ArcCtx::leak(Arc::new(7u32));
        // SAFETY: leased pointer.
        unsafe {
            ArcCtx::borrow_fire(ptr, |a| assert_eq!(**a, 7));
            ArcCtx::borrow_fire(ptr, |a| assert_eq!(**a, 7));
        }
        // SAFETY: terminal reclaim.
        drop(unsafe { ArcCtx::from_raw(ptr) }.reclaim());
    }
}
