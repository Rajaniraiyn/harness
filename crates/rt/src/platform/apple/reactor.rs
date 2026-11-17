//! I/O readiness via `dispatch_source` read/write sources (dispatch2).
//!
//! GCD fd sources are level-triggered. Each source suspends itself after
//! firing and `clear_ready` (after `WouldBlock`) resumes it, so readiness is
//! edge-style like [`RegReady`] and an unread fd never spins a GCD thread.

use std::ffi::c_void;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};

use dispatch2::{
    _dispatch_source_type_read, _dispatch_source_type_write, DispatchObject, DispatchQueue,
    DispatchRetained, DispatchSource, GlobalQueueIdentifier,
};
use lease::ArcCtx;

use crate::io::{Interest, Ready, ReadyEvent, RegReady};

pub type RawIo = std::os::fd::RawFd;

const ACTIVE: u8 = 0;
const SUSPENDED: u8 = 1;
const DROPPED: u8 = 2;

struct Dir {
    source: Option<DispatchRetained<DispatchSource>>,
    state: AtomicU8,
    bit: u8,
}

struct Shared {
    ready: RegReady,
    dirs: [Dir; 2],
}

pub struct IoRegistration {
    shared: Arc<Shared>,
}

impl IoRegistration {
    pub fn new(fd: RawIo, interest: Interest) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc_ebadf()));
        }
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::Default,
        ));
        let make = |want: Interest, ty: dispatch2::dispatch_source_type_t, bit: Ready| Dir {
            // SAFETY: valid fd + source type; the source starts suspended.
            source: interest
                .contains(want)
                .then(|| unsafe { DispatchSource::new(ty, fd as usize, 0, Some(&queue)) }),
            state: AtomicU8::new(ACTIVE),
            bit: bit.bits(),
        };
        let shared = Arc::new(Shared {
            ready: RegReady::new(),
            dirs: [
                make(
                    Interest::READABLE,
                    (&raw const _dispatch_source_type_read).cast_mut(),
                    Ready::READABLE,
                ),
                make(
                    Interest::WRITABLE,
                    (&raw const _dispatch_source_type_write).cast_mut(),
                    Ready::WRITABLE,
                ),
            ],
        });
        for (i, dir) in shared.dirs.iter().enumerate() {
            let Some(src) = &dir.source else { continue };
            let ctx = ArcCtx::leak(Arc::clone(&shared)).cast::<c_void>();
            // SAFETY: one ArcCtx lease per source; reclaimed by its cancel handler.
            unsafe { src.set_context(ctx) };
            src.set_event_handler_f(if i == 0 { fired::<0> } else { fired::<1> });
            src.set_cancel_handler_f(canceled);
            src.resume();
        }
        Ok(Self { shared })
    }

    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        self.shared.ready.poll(cx, interest)
    }

    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.shared.ready.clear(ev);
        for dir in &self.shared.dirs {
            if ev.ready().bits() & dir.bit != 0
                && let Some(src) = &dir.source
                && dir
                    .state
                    .compare_exchange(SUSPENDED, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                src.resume();
            }
        }
    }
}

const fn libc_ebadf() -> i32 {
    9
}

extern "C" fn fired<const D: usize>(ctx: *mut c_void) {
    // SAFETY: ctx is this source's lease; GCD runs the cancel handler (reclaim)
    // only after the last event handler returns.
    let shared = unsafe { ArcCtx::as_ref(ctx.cast_const().cast::<Shared>()) };
    let dir = &shared.dirs[D];
    if let Some(src) = &dir.source {
        src.suspend();
        if dir
            .state
            .compare_exchange(ACTIVE, SUSPENDED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Registration dropped meanwhile: keep the source resumable for cancel.
            src.resume();
        }
    }
    shared.ready.mark(dir.bit);
}

extern "C" fn canceled(ctx: *mut c_void) {
    // SAFETY: matching ArcCtx::leak; GCD runs this once after event handlers drain.
    drop(unsafe { ArcCtx::from_raw(ctx.cast::<Shared>()) }.reclaim());
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        for dir in &self.shared.dirs {
            if let Some(src) = &dir.source {
                // A suspended source never runs its cancel handler (and must not be released suspended).
                if dir.state.swap(DROPPED, Ordering::AcqRel) == SUSPENDED {
                    src.resume();
                }
                src.cancel();
            }
        }
    }
}
