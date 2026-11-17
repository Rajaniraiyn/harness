//! FFI ownership leases: one strong [`Arc`]/[`Box`] until a single terminal reclaim.
//!
//! - [`ArcCtx`] — recurring callbacks (`as_ref` / `borrow_fire`) + owner reclaim
//! - [`BoxCtx`] — one-shot work items
//! - [`ExclusiveArc`] — fire XOR Drop (`try_reclaim` at most once)

#![forbid(unsafe_op_in_unsafe_fn)]

use std::fmt;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

/// One strong `Arc<T>` leased to FFI as a raw pointer.
///
/// # Safety contract
/// Create with [`leak`](Self::leak). Exactly one of [`reclaim`](Self::reclaim) /
/// [`into_arc`](Self::into_arc) / [`Drop`]. Recurring callbacks use [`as_ref`](Self::as_ref)
/// or [`borrow_fire`](Self::borrow_fire) without reclaiming.
#[repr(transparent)]
pub struct ArcCtx<T: ?Sized> {
    ptr: NonNull<T>,
}

impl<T: ?Sized> fmt::Debug for ArcCtx<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArcCtx").field("ptr", &self.ptr).finish()
    }
}

impl<T> ArcCtx<T> {
    /// Leak one strong reference for FFI.
    #[inline]
    #[must_use]
    pub fn leak(arc: Arc<T>) -> *mut T {
        Arc::into_raw(arc).cast_mut()
    }

    /// Wrap a pointer from [`leak`](Self::leak).
    ///
    /// # Safety
    /// `ptr` must be a live lease for `T` that has not been reclaimed.
    #[inline]
    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        debug_assert!(!ptr.is_null());
        Self {
            // SAFETY: caller guarantees a live Arc allocation.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
        }
    }

    /// Borrow without changing the strong count.
    ///
    /// # Safety
    /// `ptr` must be a live lease, and the caller-chosen `'a` must not outlive
    /// it: no reclaim (on any thread) may happen while the reference is used.
    /// Prefer [`borrow_fire`](Self::borrow_fire), which scopes the borrow.
    #[inline]
    pub unsafe fn as_ref<'a>(ptr: *const T) -> &'a T {
        // SAFETY: caller guarantees a live Arc allocation for `T`.
        unsafe { &*ptr }
    }

    /// Terminal reclaim into an `Arc`.
    #[inline]
    #[must_use]
    pub fn into_arc(self) -> Arc<T> {
        let ptr = self.ptr.as_ptr();
        std::mem::forget(self);
        // SAFETY: ptr was Arc::into_raw; exclusive reclaim.
        unsafe { Arc::from_raw(ptr) }
    }

    /// Alias of [`into_arc`](Self::into_arc).
    #[inline]
    #[must_use]
    pub fn reclaim(self) -> Arc<T> {
        self.into_arc()
    }

    /// Recurring callback: run `f`, re-lease the same strong count.
    ///
    /// # Safety
    /// Same as [`from_raw`](Self::from_raw).
    #[inline]
    pub unsafe fn borrow_fire(ptr: *mut T, f: impl FnOnce(&Arc<T>)) {
        // SAFETY: caller guarantees a live lease. `ManuallyDrop` never releases
        // the borrowed strong count, even if `f` unwinds.
        let arc = ManuallyDrop::new(unsafe { Arc::from_raw(ptr) });
        f(&arc);
    }
}

impl<T: ?Sized> Drop for ArcCtx<T> {
    fn drop(&mut self) {
        // SAFETY: Drop means reclaim was skipped — still own one strong ref.
        unsafe {
            drop(Arc::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// One `Box<T>` leased until a terminal reclaim.
#[repr(transparent)]
pub struct BoxCtx<T: ?Sized> {
    ptr: NonNull<T>,
}

impl<T: ?Sized> fmt::Debug for BoxCtx<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxCtx").field("ptr", &self.ptr).finish()
    }
}

impl<T> BoxCtx<T> {
    #[inline]
    #[must_use]
    pub fn leak(boxed: Box<T>) -> *mut T {
        Box::into_raw(boxed)
    }

    /// # Safety
    /// `ptr` from [`leak`](Self::leak); not yet reclaimed.
    #[inline]
    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        debug_assert!(!ptr.is_null());
        Self {
            // SAFETY: caller guarantees a live Box allocation.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
        }
    }

    #[inline]
    #[must_use]
    pub fn into_box(self) -> Box<T> {
        let ptr = self.ptr.as_ptr();
        std::mem::forget(self);
        // SAFETY: ptr was Box::into_raw; exclusive reclaim.
        unsafe { Box::from_raw(ptr) }
    }

    #[inline]
    #[must_use]
    pub fn reclaim(self) -> Box<T> {
        self.into_box()
    }
}

impl<T: ?Sized> Drop for BoxCtx<T> {
    fn drop(&mut self) {
        // SAFETY: Drop means reclaim was skipped — still own the Box.
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

/// Exactly-once reclaim (callback **or** Drop).
///
/// Auto traits follow `Arc<T>` (`Send`/`Sync` only when `T: Send + Sync`).
pub struct ExclusiveArc<T> {
    ptr: AtomicPtr<T>,
    _owns: PhantomData<Arc<T>>,
}

impl<T> fmt::Debug for ExclusiveArc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExclusiveArc")
            .field("ptr", &self.ptr.load(Ordering::Relaxed))
            .finish()
    }
}

impl<T> ExclusiveArc<T> {
    #[inline]
    #[must_use]
    pub fn leak(arc: Arc<T>) -> Self {
        Self {
            ptr: AtomicPtr::new(ArcCtx::leak(arc)),
            _owns: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *mut T {
        self.ptr.load(Ordering::Acquire)
    }

    /// # Safety
    /// Do not hold the reference across a concurrent [`try_reclaim`].
    #[inline]
    pub unsafe fn as_ref(&self) -> Option<&T> {
        let p = self.as_ptr();
        if p.is_null() {
            None
        } else {
            // SAFETY: non-null ⇒ still leased.
            Some(unsafe { ArcCtx::as_ref(p) })
        }
    }

    #[inline]
    #[must_use]
    pub fn try_reclaim(&self) -> Option<Arc<T>> {
        let p = self.ptr.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if p.is_null() {
            None
        } else {
            // SAFETY: first successful swap owns the lease.
            Some(unsafe { ArcCtx::from_raw(p) }.reclaim())
        }
    }
}

impl<T> Drop for ExclusiveArc<T> {
    fn drop(&mut self) {
        let _ = self.try_reclaim();
    }
}

#[cfg(any(test, kani))]
#[allow(
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block
)]
mod checks {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub fn arc_leak_reclaim_once() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct Probe;
        impl Drop for Probe {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        DROPS.store(0, Ordering::Relaxed);
        let ptr = ArcCtx::leak(Arc::new(Probe));
        drop(unsafe { ArcCtx::from_raw(ptr) }.reclaim());
        assert!(DROPS.load(Ordering::Relaxed) == 1);
    }

    pub fn borrow_fire_then_reclaim() {
        let ptr = ArcCtx::leak(Arc::new(7u32));
        unsafe {
            ArcCtx::borrow_fire(ptr, |a| {
                assert!(**a == 7);
            });
            ArcCtx::borrow_fire(ptr, |a| {
                assert!(**a == 7);
            });
            assert!(*ArcCtx::as_ref(ptr) == 7);
        }
        drop(unsafe { ArcCtx::from_raw(ptr) }.reclaim());
    }

    pub fn ffi_recurring_then_owner_reclaim(fires: u8) {
        let ptr = ArcCtx::leak(Arc::new(1u8));
        for _ in 0..fires {
            unsafe {
                ArcCtx::borrow_fire(ptr, |_| {});
            }
        }
        let arc = unsafe { ArcCtx::from_raw(ptr) }.reclaim();
        assert!(Arc::strong_count(&arc) == 1);
    }

    /// A panicking callback must not release the leased strong count.
    #[cfg(test)]
    pub fn borrow_fire_unwind_keeps_lease() {
        let ptr = ArcCtx::leak(Arc::new(5u32));
        let r = std::panic::catch_unwind(|| unsafe {
            ArcCtx::borrow_fire(ptr, |_| panic!("callback"));
        });
        assert!(r.is_err());
        let arc = unsafe { ArcCtx::from_raw(ptr) }.reclaim();
        assert!(Arc::strong_count(&arc) == 1 && *arc == 5);
    }

    pub fn box_leak_reclaim_once() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct Probe;
        impl Drop for Probe {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        DROPS.store(0, Ordering::Relaxed);
        let ptr = BoxCtx::leak(Box::new(Probe));
        drop(unsafe { BoxCtx::from_raw(ptr) }.reclaim());
        assert!(DROPS.load(Ordering::Relaxed) == 1);
    }

    pub fn exclusive_once(fire_first: bool) {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct Probe;
        impl Drop for Probe {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        DROPS.store(0, Ordering::Relaxed);
        let gate = ExclusiveArc::leak(Arc::new(Probe));
        if fire_first {
            assert!(gate.try_reclaim().is_some());
            assert!(gate.try_reclaim().is_none());
        }
        drop(gate);
        assert!(DROPS.load(Ordering::Relaxed) == 1);
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn leak_reclaim_drops_once() {
        checks::arc_leak_reclaim_once();
    }

    #[test]
    fn borrow_fire_keeps_alive() {
        checks::borrow_fire_then_reclaim();
    }

    #[test]
    fn recurring_then_reclaim() {
        checks::ffi_recurring_then_owner_reclaim(3);
    }

    #[test]
    fn borrow_fire_unwind_safe() {
        checks::borrow_fire_unwind_keeps_lease();
    }

    #[test]
    fn exclusive_arc_auto_traits_follow_arc() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<super::ExclusiveArc<u32>>();
        // `ExclusiveArc<Rc<_>>: !Send` is enforced by `PhantomData<Arc<T>>`.
    }

    #[test]
    fn box_leak_reclaim_drops_once() {
        checks::box_leak_reclaim_once();
    }

    #[test]
    fn exclusive_reclaim_once() {
        checks::exclusive_once(true);
        checks::exclusive_once(false);
    }
}

#[cfg(kani)]
mod verify {
    use super::checks;

    #[kani::proof]
    fn arc_leak_reclaim_drops_once() {
        checks::arc_leak_reclaim_once();
    }

    #[kani::proof]
    fn borrow_fire_then_reclaim() {
        checks::borrow_fire_then_reclaim();
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn ffi_recurring_owner_reclaims() {
        let fires: u8 = kani::any();
        kani::assume(fires <= 3);
        checks::ffi_recurring_then_owner_reclaim(fires);
    }

    #[kani::proof]
    fn ffi_oneshot_exclusive() {
        checks::exclusive_once(kani::any());
    }

    #[kani::proof]
    fn box_leak_reclaim_once() {
        checks::box_leak_reclaim_once();
    }

    #[kani::proof]
    fn single_terminal_no_double_free() {
        let gate = super::ExclusiveArc::leak(std::sync::Arc::new(kani::any::<u32>()));
        let first: bool = kani::any();
        if first {
            assert!(gate.try_reclaim().is_some());
        }
        assert!(gate.try_reclaim().is_some() != first);
        assert!(gate.try_reclaim().is_none());
    }
}
