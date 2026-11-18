//! I/O readiness via GCD read / write sources on the runtime's `QoS` queue.
//!
//! GCD fd sources are level-triggered. Each source suspends itself after
//! firing (reporting its direction disarmed) and core's re-arm resumes it, so
//! an unread fd never spins a GCD thread and an idle registration costs nothing.
//!
//! Descriptor lifetime: cancellation is asynchronous, and Apple requires the
//! watched descriptor to stay open until every source on it has run its
//! cancel handler. The sources therefore watch a duplicate this backend owns,
//! closed with the last cancel handler, so the caller may close (and the
//! process reuse) its own fd as soon as the `Registration` drops.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use dispatch2::{
    _dispatch_source_type_read, _dispatch_source_type_write, DispatchObject, DispatchRetained,
    DispatchSource, dispatch_source_type_t,
};
use qos::Qos;

use super::global_queue;
use crate::io::Ready;
use crate::platform::{Interest, IoSource, RegReady};
use crate::task::contain;

/// POSIX file descriptor.
pub(crate) type RawIo = std::os::fd::RawFd;

const ACTIVE: u8 = 0;
const SUSPENDED: u8 = 1;
const DROPPED: u8 = 2;

#[derive(Debug)]
struct Dir {
    source: Option<DispatchRetained<DispatchSource>>,
    state: AtomicU8,
    bit: u8,
}

/// Context of both sources (one strong count each, reclaimed by its cancel handler).
#[derive(Debug)]
struct Shared {
    ready: Arc<RegReady>,
    dirs: [Dir; 2],
    /// The duplicate both sources watch; closed when the last count goes
    /// (after `OsIo::drop` and every cancel handler).
    _fd: OwnedFd,
}

/// One fd's read and/or write dispatch sources.
#[derive(Debug)]
pub(crate) struct OsIo {
    shared: Arc<Shared>,
}

impl IoSource for OsIo {
    fn new(fd: RawIo, interest: Interest, ready: &Arc<RegReady>, qos: Qos) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        // SAFETY: plain syscall on a caller-owned open fd; result checked.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fresh fd we own.
        let dup = unsafe { OwnedFd::from_raw_fd(dup) };
        let watched = dup.as_raw_fd() as usize;
        let queue = global_queue(qos);
        let make = |want: Interest, ty: dispatch_source_type_t, bit: Ready| Dir {
            // SAFETY: valid fd (owned by `Shared`, open until the sources are
            // cancelled) + source type; the source starts suspended.
            source: interest
                .contains(want)
                .then(|| unsafe { DispatchSource::new(ty, watched, 0, Some(&queue)) }),
            state: AtomicU8::new(ACTIVE),
            bit: bit.bits(),
        };
        let shared = Arc::new(Shared {
            ready: Arc::clone(ready),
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
            _fd: dup,
        });
        for (i, dir) in shared.dirs.iter().enumerate() {
            let Some(src) = &dir.source else { continue };
            let ctx = Arc::into_raw(Arc::clone(&shared))
                .cast_mut()
                .cast::<c_void>();
            // SAFETY: one strong count per source; reclaimed by its cancel handler.
            unsafe { src.set_context(ctx) };
            src.set_event_handler_f(if i == 0 { fired::<0> } else { fired::<1> });
            src.set_cancel_handler_f(canceled);
            src.resume();
        }
        Ok(Self { shared })
    }

    fn arm(&self, interest: Interest) -> io::Result<()> {
        for dir in &self.shared.dirs {
            if interest.bits() & dir.bit != 0
                && let Some(src) = &dir.source
                && dir
                    .state
                    .compare_exchange(SUSPENDED, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                src.resume();
            }
        }
        Ok(())
    }
}

extern "C" fn fired<const D: usize>(ctx: *mut c_void) {
    // SAFETY: ctx holds a strong count; GCD runs the cancel handler (reclaim)
    // only after the last event handler returns.
    let shared = unsafe { &*ctx.cast_const().cast::<Shared>() };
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
    // Wakers are arbitrary code; this is a non-unwinding C callback.
    contain(|| shared.ready.mark(dir.bit, dir.bit));
}

extern "C" fn canceled(ctx: *mut c_void) {
    // SAFETY: matching `Arc::into_raw`; GCD runs this once after event handlers drain.
    let shared = unsafe { Arc::from_raw(ctx.cast_const().cast::<Shared>()) };
    // The last count also closes the watched duplicate (and may drop wakers).
    contain(|| drop(shared));
}

impl Drop for OsIo {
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
