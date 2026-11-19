//! Global allocator: counts live bytes / blocks; with `SOAK_TRACK=1` (read once, at the
//! first allocation) every block carries a header with its sequence number and a stack
//! trace, linked into one list, so the live blocks allocated in a window can be listed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

pub static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
pub static LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);
/// Peak of LIVE_BYTES since the last [`take_peak`].
pub static PEAK: AtomicUsize = AtomicUsize::new(0);

pub fn take_peak() -> usize {
    PEAK.swap(LIVE_BYTES.load(Ordering::Relaxed), Ordering::Relaxed)
}
pub static SEQ: AtomicU64 = AtomicU64::new(1);
static MODE: AtomicU8 = AtomicU8::new(0);

pub const FRAMES: usize = 24;
const HDR: usize = std::mem::size_of::<Hdr>();

#[repr(C, align(16))]
struct Hdr {
    prev: *mut Hdr,
    next: *mut Hdr,
    seq: u64,
    size: usize,
    frames: [usize; FRAMES],
}

static LOCK: AtomicBool = AtomicBool::new(false);
static mut HEAD: *mut Hdr = std::ptr::null_mut();

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(skip: u32, n: u32, out: *mut *mut c_void, hash: *mut u32) -> u16;
    fn GetEnvironmentVariableW(name: *const u16, buf: *mut u16, n: u32) -> u32;
    fn HeapCreate(opts: u32, init: usize, max: usize) -> *mut c_void;
    fn HeapAlloc(h: *mut c_void, flags: u32, n: usize) -> *mut c_void;
    fn HeapReAlloc(h: *mut c_void, flags: u32, p: *mut c_void, n: usize) -> *mut c_void;
    fn HeapFree(h: *mut c_void, flags: u32, p: *mut c_void) -> i32;
}

/// `SOAK_TRACK=2`: Rust's blocks live in their own heap, apart from the OS's.
pub static PRIV: std::sync::atomic::AtomicPtr<c_void> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

fn priv_heap() -> *mut c_void {
    let h = PRIV.load(Ordering::Acquire);
    if !h.is_null() {
        return h;
    }
    // SAFETY: plain heap creation.
    let new = unsafe { HeapCreate(0, 0, 0) };
    match PRIV.compare_exchange(std::ptr::null_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(cur) => cur,
    }
}

fn lock() {
    while LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        std::hint::spin_loop();
    }
}
fn unlock() {
    LOCK.store(false, Ordering::Release);
}

pub fn tracking() -> bool {
    mode() == 2
}

fn mode() -> u8 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    let name = [
        b'S' as u16, b'O' as u16, b'A' as u16, b'K' as u16, b'_' as u16, b'T' as u16,
        b'R' as u16, b'A' as u16, b'C' as u16, b'K' as u16, 0,
    ];
    let mut buf = [0u16; 8];
    // SAFETY: valid buffers.
    let n = unsafe { GetEnvironmentVariableW(name.as_ptr(), buf.as_mut_ptr(), 8) };
    let m = if n > 0 && buf[0] == u16::from(b'1') {
        2
    } else if n > 0 && buf[0] == u16::from(b'2') {
        3
    } else {
        1
    };
    MODE.store(m, Ordering::Relaxed);
    m
}

/// Allocations by log2(size) class: count, bytes.
pub static HIST: [AtomicU64; 40] = [const { AtomicU64::new(0) }; 40];
pub static HIST_BYTES: [AtomicU64; 40] = [const { AtomicU64::new(0) }; 40];
/// Ring of the latest allocations of at least [`BIG`] bytes (tracking mode).
pub const BIG: usize = 4096;
pub const RING: usize = 8192;
pub static RING_AT: AtomicUsize = AtomicUsize::new(0);
pub static mut RING_LOG: [(usize, [usize; FRAMES]); RING] = [(0, [0; FRAMES]); RING];

fn hist(size: usize) {
    PEAK.fetch_max(LIVE_BYTES.load(Ordering::Relaxed), Ordering::Relaxed);
    let c = (usize::BITS - size.leading_zeros()) as usize;
    HIST[c.min(39)].fetch_add(1, Ordering::Relaxed);
    HIST_BYTES[c.min(39)].fetch_add(size as u64, Ordering::Relaxed);
}

pub struct Counting;

impl Counting {
    unsafe fn alloc_tracked(layout: Layout) -> *mut u8 {
        let full = unsafe { Layout::from_size_align_unchecked(layout.size() + HDR, 16) };
        let p = unsafe { System.alloc(full) };
        if p.is_null() {
            return p;
        }
        let h = p.cast::<Hdr>();
        unsafe {
            (*h).seq = SEQ.fetch_add(1, Ordering::Relaxed);
            (*h).size = layout.size();
            (*h).frames = [0; FRAMES];
            RtlCaptureStackBackTrace(
                2,
                FRAMES as u32,
                (*h).frames.as_mut_ptr().cast(),
                std::ptr::null_mut(),
            );
            if layout.size() >= BIG {
                let i = RING_AT.fetch_add(1, Ordering::Relaxed) % RING;
                let slot = &raw mut RING_LOG[i];
                (*slot).0 = layout.size();
                (*slot).1 = (*h).frames;
            }
            lock();
            (*h).prev = std::ptr::null_mut();
            (*h).next = HEAD;
            if !HEAD.is_null() {
                (*HEAD).prev = h;
            }
            HEAD = h;
            unlock();
            p.add(HDR)
        }
    }

    unsafe fn dealloc_tracked(ptr: *mut u8, layout: Layout) {
        unsafe {
            let h = ptr.sub(HDR).cast::<Hdr>();
            lock();
            if (*h).prev.is_null() {
                HEAD = (*h).next;
            } else {
                (*(*h).prev).next = (*h).next;
            }
            if !(*h).next.is_null() {
                (*(*h).next).prev = (*h).prev;
            }
            unlock();
            let full = Layout::from_size_align_unchecked(layout.size() + HDR, 16);
            System.dealloc(h.cast(), full);
        }
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if mode() == 3 && layout.align() <= 16 {
            let p = unsafe { HeapAlloc(priv_heap(), 0, layout.size()) }.cast::<u8>();
            if !p.is_null() {
                LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
                LIVE_BLOCKS.fetch_add(1, Ordering::Relaxed);
                hist(layout.size());
            }
            return p;
        }
        let p = if mode() == 2 && layout.align() <= 16 {
            unsafe { Self::alloc_tracked(layout) }
        } else {
            unsafe { System.alloc(layout) }
        };
        if !p.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            LIVE_BLOCKS.fetch_add(1, Ordering::Relaxed);
            hist(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        LIVE_BLOCKS.fetch_sub(1, Ordering::Relaxed);
        if mode() == 3 && layout.align() <= 16 {
            unsafe { HeapFree(priv_heap(), 0, ptr.cast()) };
            return;
        }
        if mode() == 2 && layout.align() <= 16 {
            unsafe { Self::dealloc_tracked(ptr, layout) }
        } else {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if mode() == 3 && layout.align() <= 16 {
            let p = unsafe { HeapReAlloc(priv_heap(), 0, ptr.cast(), new_size) }.cast::<u8>();
            if !p.is_null() {
                hist(new_size);
                LIVE_BYTES.fetch_add(new_size, Ordering::Relaxed);
                LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
            }
            return p;
        }
        if mode() == 2 && layout.align() <= 16 {
            let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
            let p = unsafe { self.alloc(new) };
            if !p.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr, p, layout.size().min(new_size));
                    self.dealloc(ptr, layout);
                }
            }
            p
        } else {
            let p = unsafe { System.realloc(ptr, layout, new_size) };
            if !p.is_null() {
                hist(new_size);
                LIVE_BYTES.fetch_add(new_size, Ordering::Relaxed);
                LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
            }
            p
        }
    }
}

/// A live tracked block.
pub struct Live {
    pub seq: u64,
    pub size: usize,
    pub frames: [usize; FRAMES],
}

/// Live tracked blocks with `lo <= seq < hi`.
pub fn live_between(lo: u64, hi: u64) -> Vec<Live> {
    if !tracking() {
        return Vec::new();
    }
    lock();
    let mut n = 0usize;
    // SAFETY: list guarded by LOCK.
    unsafe {
        let mut h = HEAD;
        while !h.is_null() {
            n += 1;
            h = (*h).next;
        }
    }
    unlock();
    let mut out: Vec<Live> = Vec::with_capacity(n + 4096);
    lock();
    unsafe {
        let mut h = HEAD;
        while !h.is_null() && out.len() < out.capacity() {
            if (*h).seq >= lo && (*h).seq < hi {
                out.push(Live {
                    seq: (*h).seq,
                    size: (*h).size,
                    frames: (*h).frames,
                });
            }
            h = (*h).next;
        }
    }
    unlock();
    out
}
