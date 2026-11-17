//! Page-aligned slab pool → [`Bytes`] via `from_owner` (WinHTTP / curl write paths).

// Used by Win/Linux/Android hot body paths; Apple keeps ImmNsData owners (zero-copy).
#![cfg_attr(target_vendor = "apple", allow(dead_code))]

use std::alloc::{Layout, alloc, dealloc};
use std::num::NonZeroUsize;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use bytes::Bytes;

use crate::util::lock;

/// Soft max slabs retained in the freelist.
pub(crate) const MAX_FREE: usize = 32;

/// 64 KiB payload per slab — matches common OS socket buffer pages.
pub(crate) const CHUNK_SIZE: usize = 64 * 1024;

/// Page alignment for DMA-friendly / OS buffer reuse.
pub(crate) const ALIGN: usize = 4096;

/// Compile-time layout for every slab (size + align checked once).
pub(crate) const SLAB_LAYOUT: Layout = match Layout::from_size_align(CHUNK_SIZE, ALIGN) {
    Ok(l) => l,
    Err(_) => panic!("invalid slab layout"),
};

/// Non-zero chunk size for APIs that reject zero-length buffers.
pub(crate) const CHUNK_SIZE_NZ: NonZeroUsize = match NonZeroUsize::new(CHUNK_SIZE) {
    Some(n) => n,
    None => panic!("CHUNK_SIZE is non-zero"),
};

#[repr(transparent)]
struct Slab {
    ptr: NonNull<u8>,
}

// SAFETY: exclusive ownership of the allocation until returned to the pool.
unsafe impl Send for Slab {}
// SAFETY: exclusive ownership of the allocation until returned to the pool.
unsafe impl Sync for Slab {}

impl Slab {
    #[inline]
    fn allocate() -> Option<Self> {
        // SAFETY: `SLAB_LAYOUT` is a valid size/align pair.
        let ptr = unsafe { alloc(SLAB_LAYOUT) };
        NonNull::new(ptr).map(|ptr| Self { ptr })
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr was allocated with `SLAB_LAYOUT`; exclusive &mut self.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), CHUNK_SIZE) }
    }

    #[inline]
    fn as_slice(&self, len: usize) -> &[u8] {
        // SAFETY: ptr valid for CHUNK_SIZE; len clamped.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len.min(CHUNK_SIZE)) }
    }
}

impl Drop for Slab {
    fn drop(&mut self) {
        // SAFETY: allocated with the same layout.
        unsafe { dealloc(self.ptr.as_ptr(), SLAB_LAYOUT) };
    }
}

struct PoolInner {
    free: Mutex<Vec<Slab>>,
}

impl PoolInner {
    #[inline]
    fn release(&self, slab: Slab) {
        let mut free = lock(&self.free);
        if free.len() < MAX_FREE {
            free.push(slab);
        }
    }
}

/// Shared pool of page-aligned slabs.
#[derive(Clone)]
pub(crate) struct BufferPool {
    inner: Arc<PoolInner>,
}

impl Default for BufferPool {
    #[inline]
    fn default() -> Self {
        Self {
            inner: Arc::new(PoolInner {
                free: Mutex::new(Vec::new()),
            }),
        }
    }
}

impl BufferPool {
    pub(crate) fn with_capacity(slabs: usize) -> Self {
        let n = slabs.min(MAX_FREE);
        let mut free = Vec::with_capacity(n);
        free.extend((0..n).filter_map(|_| Slab::allocate()));
        Self {
            inner: Arc::new(PoolInner {
                free: Mutex::new(free),
            }),
        }
    }

    /// Mutable slab for filling; call [`PooledBuf::freeze`] to get [`Bytes`].
    #[inline]
    pub(crate) fn checkout(&self) -> Option<PooledBuf> {
        let slab = lock(&self.inner.free).pop().or_else(Slab::allocate)?;
        Some(PooledBuf {
            slab: Some(slab),
            pool: Arc::clone(&self.inner),
        })
    }

    /// Copy `src` into a pooled slab (or heap `Bytes` if larger than [`CHUNK_SIZE`]).
    /// Used by curl / Android when the OS buffer is not caller-owned for freeze.
    pub(crate) fn copy_from(&self, src: &[u8]) -> Bytes {
        if src.is_empty() {
            return Bytes::new();
        }
        if src.len() > CHUNK_SIZE_NZ.get() {
            return Bytes::copy_from_slice(src);
        }
        match self.checkout() {
            Some(mut buf) => {
                // SAFETY: len ≤ CHUNK_SIZE checked above.
                buf.as_mut_slice()[..src.len()].copy_from_slice(src);
                buf.freeze(src.len())
            }
            None => Bytes::copy_from_slice(src),
        }
    }
}

/// Checked-out slab. Drop returns it to the pool unless frozen into [`Bytes`].
pub(crate) struct PooledBuf {
    slab: Option<Slab>,
    pool: Arc<PoolInner>,
}

impl PooledBuf {
    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        self.slab
            .as_mut()
            .map(Slab::as_mut_slice)
            .expect("pooled buf holds a slab")
    }

    /// Turn the first `len` bytes into a [`Bytes`] that returns the slab on drop.
    #[inline]
    pub(crate) fn freeze(mut self, len: usize) -> Bytes {
        let slab = self.slab.take().expect("slab");
        let len = len.min(CHUNK_SIZE);
        Bytes::from_owner(OwnedSlab {
            slab: Some(slab),
            pool: Arc::clone(&self.pool),
            len,
        })
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        if let Some(slab) = self.slab.take() {
            self.pool.release(slab);
        }
    }
}

struct OwnedSlab {
    slab: Option<Slab>,
    pool: Arc<PoolInner>,
    len: usize,
}

// SAFETY: slab is exclusively owned until returned to the pool.
unsafe impl Send for OwnedSlab {}
// SAFETY: slab is exclusively owned until returned to the pool.
unsafe impl Sync for OwnedSlab {}

impl AsRef<[u8]> for OwnedSlab {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.slab
            .as_ref()
            .map(|s| s.as_slice(self.len))
            .unwrap_or(&[])
    }
}

impl Drop for OwnedSlab {
    fn drop(&mut self) {
        if let Some(slab) = self.slab.take() {
            self.pool.release(slab);
        }
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub fn layout_ok() {
        assert!(SLAB_LAYOUT.size() == CHUNK_SIZE);
        assert!(SLAB_LAYOUT.align() == ALIGN);
        assert!(CHUNK_SIZE_NZ.get() == CHUNK_SIZE);
    }

    #[cfg(test)]
    pub fn pool_roundtrip() {
        let pool = BufferPool::with_capacity(1);
        let mut buf = pool.checkout().expect("slab");
        let slice = buf.as_mut_slice();
        assert!(slice.len() == CHUNK_SIZE);
        assert!((slice.as_ptr() as usize).is_multiple_of(ALIGN));
        slice[0] = 7;
        drop(buf);
        let mut buf2 = pool.checkout().expect("slab");
        assert!(buf2.as_mut_slice()[0] == 7);
    }

    #[cfg(test)]
    pub fn freeze_reuses_slab() {
        let pool = BufferPool::with_capacity(0);
        let bytes = pool.copy_from(b"hello");
        assert!(&bytes[..] == b"hello");
        drop(bytes);
        let mut buf = pool.checkout().expect("slab");
        assert!(&buf.as_mut_slice()[..5] == b"hello");
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn layout_is_page_aligned() {
        checks::layout_ok();
    }

    #[test]
    fn pool_roundtrip_aligned() {
        checks::pool_roundtrip();
    }

    #[test]
    fn freeze_returns_to_pool() {
        checks::freeze_reuses_slab();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn layout_is_page_aligned() {
        super::checks::layout_ok();
    }
}
