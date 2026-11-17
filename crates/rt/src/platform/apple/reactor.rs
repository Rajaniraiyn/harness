//! I/O interest via `dispatch_source` (dispatch2).

use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use dispatch2::{
    _dispatch_source_type_read, _dispatch_source_type_write, DispatchObject, DispatchQueue,
    DispatchRetained, DispatchSource, GlobalQueueIdentifier,
};

use crate::io::{Interest, Ready, RegReady};
use lease::ArcCtx;

pub type RawIo = std::os::fd::RawFd;

struct SourceState {
    ready: RegReady,
    source: DispatchRetained<DispatchSource>,
    bit: u8,
}

pub struct IoRegistration {
    read: Option<Arc<SourceState>>,
    write: Option<Arc<SourceState>>,
}

impl IoRegistration {
    pub fn new(fd: RawIo, interest: Interest) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(9)); // EBADF
        }
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::Default,
        ));
        // SAFETY: linker symbols for DISPATCH_SOURCE_TYPE_{READ,WRITE}.
        let read_ty = unsafe { std::ptr::from_ref(&_dispatch_source_type_read).cast_mut() };
        // SAFETY: linker symbol for DISPATCH_SOURCE_TYPE_WRITE.
        let write_ty = unsafe { std::ptr::from_ref(&_dispatch_source_type_write).cast_mut() };
        let read = if interest.contains(Interest::READABLE) {
            Some(make_source(&queue, fd, read_ty, Ready::READABLE.bits())?)
        } else {
            None
        };
        let write = if interest.contains(Interest::WRITABLE) {
            Some(make_source(&queue, fd, write_ty, Ready::WRITABLE.bits())?)
        } else {
            None
        };
        Ok(Self { read, write })
    }

    pub fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        let mut bits = 0u8;
        if interest.contains(Interest::READABLE)
            && let Some(s) = &self.read
            && let Poll::Ready(Ok(r)) = s.ready.poll(cx, Interest::READABLE)
        {
            bits |= r.bits();
        }
        if interest.contains(Interest::WRITABLE)
            && let Some(s) = &self.write
            && let Poll::Ready(Ok(r)) = s.ready.poll(cx, Interest::WRITABLE)
        {
            bits |= r.bits();
        }
        if bits == 0 {
            Poll::Pending
        } else {
            Poll::Ready(Ok(Ready::from_bits(bits)))
        }
    }
}

fn make_source(
    queue: &DispatchQueue,
    fd: RawIo,
    ty: dispatch2::dispatch_source_type_t,
    bit: u8,
) -> io::Result<Arc<SourceState>> {
    // SAFETY: fd + type are valid for dispatch_source_create; source starts suspended.
    let source = unsafe { DispatchSource::new(ty, fd as usize, 0, Some(queue)) };
    let state = Arc::new(SourceState {
        ready: RegReady::new(),
        source,
        bit,
    });
    let ctx = ArcCtx::leak(Arc::clone(&state)) as *mut _;
    // SAFETY: ArcCtx lease held until cancel handler; event handler borrows.
    unsafe {
        state.source.set_context(ctx);
    }
    state.source.set_event_handler_f(source_fired);
    // Cancel handler runs after the last event handler — safe reclaim point.
    state.source.set_cancel_handler_f(source_canceled);
    state.source.resume();
    Ok(state)
}

extern "C" fn source_fired(ctx: *mut std::ffi::c_void) {
    // SAFETY: set_context pointer from ArcCtx::leak; cancel handler owns reclaim.
    unsafe {
        ArcCtx::borrow_fire(ctx as *mut SourceState, |state| {
            state.ready.mark(state.bit);
        });
    }
}

extern "C" fn source_canceled(ctx: *mut std::ffi::c_void) {
    // SAFETY: matching ArcCtx::leak; GCD runs this once after event handlers drain.
    drop(unsafe { ArcCtx::from_raw(ctx as *mut SourceState) }.reclaim());
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        for s in [self.read.take(), self.write.take()].into_iter().flatten() {
            // Schedules `source_canceled` (async reclaim of the ArcCtx lease).
            s.source.cancel();
        }
    }
}
