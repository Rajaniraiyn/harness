//! Slab pool → [`Bytes`] via `from_owner` for backends that read *into* a
//! caller buffer (WinHTTP `WinHttpReadData`). Backends handed a borrowed OS
//! buffer should use [`crate::reactor::ChunkSender::push_slice`] instead.
//!
//! Slabs are zero-initialised on first allocation (no `&mut [u8]` over
//! uninitialised memory) and allocated lazily; at most [`MAX_FREE`] idle
//! slabs are retained per pool.

#![allow(dead_code)] // API surface shared with the Windows backend.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use bytes::Bytes;

use crate::util::lock;

/// Max idle slabs retained in the freelist (8 × 64 KiB = 512 KiB per pool).
pub(crate) const MAX_FREE: usize = 8;

/// 64 KiB payload per slab.
pub(crate) const CHUNK_SIZE: usize = 64 * 1024;

const SLAB_LAYOUT: Layout = match Layout::from_size_align(CHUNK_SIZE, 4096) {
    Ok(l) => l,
    Err(_) => panic!("invalid slab layout"),
};

struct Slab {
    ptr: NonNull<u8>,
}

// SAFETY: the slab exclusively owns its allocation; it is plain bytes.
unsafe impl Send for Slab {}
// SAFETY: shared access only reads initialised bytes.
unsafe impl Sync for Slab {}

impl Slab {
    fn allocate() -> Option<Self> {
        // SAFETY: `SLAB_LAYOUT` has non-zero size. Zeroed so every byte is
        // initialised before any slice is formed over it.
        let ptr = unsafe { alloc_zeroed(SLAB_LAYOUT) };
        NonNull::new(ptr).map(|ptr| Self { ptr })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: valid, initialised (zeroed / previously written) allocation
        // of CHUNK_SIZE bytes, exclusively borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), CHUNK_SIZE) }
    }

    fn as_slice(&self, len: usize) -> &[u8] {
        // SAFETY: valid, initialised allocation; `len` clamped to its size.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len.min(CHUNK_SIZE)) }
    }
}

impl Drop for Slab {
    fn drop(&mut self) {
        // SAFETY: allocated by `alloc_zeroed` with the same layout.
        unsafe { dealloc(self.ptr.as_ptr(), SLAB_LAYOUT) };
    }
}

struct PoolInner {
    free: Mutex<Vec<Slab>>,
}

impl PoolInner {
    fn release(&self, slab: Slab) {
        let mut free = lock(&self.free);
        if free.len() < MAX_FREE {
            free.push(slab);
        }
    }
}

/// Shared pool of reusable 64 KiB slabs.
#[derive(Clone)]
pub(crate) struct BufferPool {
    inner: Arc<PoolInner>,
}

impl Default for BufferPool {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

impl BufferPool {
    /// Pool whose freelist can hold `slabs` idle slabs without reallocating.
    /// Slabs themselves are allocated lazily on first checkout.
    pub(crate) fn with_capacity(slabs: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                free: Mutex::new(Vec::with_capacity(slabs.min(MAX_FREE))),
            }),
        }
    }

    /// Mutable slab for filling; call [`PooledBuf::freeze`] to get [`Bytes`].
    pub(crate) fn checkout(&self) -> Option<PooledBuf> {
        let slab = lock(&self.inner.free).pop().or_else(Slab::allocate)?;
        Some(PooledBuf {
            slab: Some(slab),
            pool: Arc::clone(&self.inner),
        })
    }

    /// Exact-size copy of `src` (small copies don't pin a 64 KiB slab).
    pub(crate) fn copy_from(&self, src: &[u8]) -> Bytes {
        Bytes::copy_from_slice(src)
    }
}

/// Checked-out slab. Drop returns it to the pool unless frozen into [`Bytes`].
pub(crate) struct PooledBuf {
    slab: Option<Slab>,
    pool: Arc<PoolInner>,
}

impl PooledBuf {
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        self.slab
            .as_mut()
            .map(Slab::as_mut_slice)
            .expect("pooled buf holds a slab")
    }

    /// First `len` bytes as [`Bytes`]; the slab returns to the pool on drop.
    pub(crate) fn freeze(mut self, len: usize) -> Bytes {
        let slab = self.slab.take().expect("pooled buf holds a slab");
        Bytes::from_owner(OwnedSlab {
            slab: Some(slab),
            pool: Arc::clone(&self.pool),
            len: len.min(CHUNK_SIZE),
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

impl AsRef<[u8]> for OwnedSlab {
    fn as_ref(&self) -> &[u8] {
        self.slab.as_ref().map_or(&[], |s| s.as_slice(self.len))
    }
}

impl Drop for OwnedSlab {
    fn drop(&mut self) {
        if let Some(slab) = self.slab.take() {
            self.pool.release(slab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_is_zeroed_and_reused() {
        let pool = BufferPool::with_capacity(1);
        let mut buf = pool.checkout().expect("slab");
        assert!(buf.as_mut_slice().iter().all(|&b| b == 0));
        buf.as_mut_slice()[0] = 7;
        let bytes = buf.freeze(1);
        assert_eq!(&bytes[..], &[7]);
        drop(bytes);
        let mut again = pool.checkout().expect("slab");
        assert_eq!(again.as_mut_slice()[0], 7);
    }

    #[test]
    fn freelist_is_bounded() {
        let pool = BufferPool::default();
        let bufs: Vec<_> = (0..MAX_FREE + 4).filter_map(|_| pool.checkout()).collect();
        drop(bufs);
        assert_eq!(lock(&pool.inner.free).len(), MAX_FREE);
    }
}
