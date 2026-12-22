//! The terminal lease: one raw session per process, plus the hand-off that
//! lets a signal handler, the panic hook or a console control handler
//! restore the terminal without racing the session that owns it.
//!
//! ```text
//! FREE ─claim→ CLAIMED ─publish→ RAW ─begin_restore→ RESTORING ─end_restore→ CLAIMED ─release→ FREE
//!                                 RAW | RESTORING ─fatal→ FATAL (never left)
//! ```
//!
//! The saved modes and restore bytes ([`Slot`]s) are written only by the
//! holder in `CLAIMED` and read only by whoever moved the lease out of `RAW`
//! (into `RESTORING` or `FATAL`). The pure transition function [`step`] is
//! the single definition; [`Lease`] applies it with compare-and-swap, and
//! `verify.rs` proves its structural properties under Kani.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU8, Ordering};

/// No session holds the terminal.
pub(crate) const FREE: u8 = 0;
/// Held by a session; the slots are not being read.
pub(crate) const CLAIMED: u8 = 1;
/// The terminal may be raw; the slots hold what restores it.
pub(crate) const RAW: u8 = 2;
/// A restore is reading the slots.
pub(crate) const RESTORING: u8 = 3;
/// A fatal exit took the lease to restore on the way out; never left.
pub(crate) const FATAL: u8 = 4;

/// A lease transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) enum Op {
    Claim,
    Publish,
    BeginRestore,
    EndRestore,
    Fatal,
    Release,
}

/// The state after `op` from `state`, or `None` if `op` is not allowed there.
#[expect(
    clippy::match_same_arms,
    reason = "one arm per transition of the diagram"
)]
pub(crate) const fn step(state: u8, op: Op) -> Option<u8> {
    match (state, op) {
        (FREE, Op::Claim) => Some(CLAIMED),
        (CLAIMED, Op::Publish) => Some(RAW),
        (RAW, Op::BeginRestore) => Some(RESTORING),
        (RESTORING, Op::EndRestore) => Some(CLAIMED),
        (RAW | RESTORING, Op::Fatal) => Some(FATAL),
        (CLAIMED, Op::Release) => Some(FREE),
        _ => None,
    }
}

/// The process-wide lease word.
#[derive(Debug)]
pub(crate) struct Lease(AtomicU8);

impl Lease {
    pub(crate) const fn new() -> Self {
        Self(AtomicU8::new(FREE))
    }

    pub(crate) fn get(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }

    /// Apply `op`; returns the state it was applied in. Async-signal-safe.
    pub(crate) fn apply(&self, op: Op) -> Option<u8> {
        let mut seen = self.0.load(Ordering::Acquire);
        loop {
            let next = step(seen, op)?;
            match self
                .0
                .compare_exchange_weak(seen, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(seen),
                Err(now) => seen = now,
            }
        }
    }

    /// Release once no restore on another thread still reads the slots (a
    /// few syscalls long). Spins forever under `FATAL`: the process is ending.
    pub(crate) fn release(&self) {
        while self.apply(Op::Release).is_none() {
            if self.get() == FREE {
                return;
            }
            std::thread::yield_now();
        }
    }

    /// Run `restore` if the lease was `RAW`: `RAW → RESTORING`, `restore()`,
    /// back to `CLAIMED` (unless a fatal exit took it meanwhile). Idempotent;
    /// async-signal-safe if `restore` is.
    pub(crate) fn restore(&self, restore: impl FnOnce()) -> bool {
        if self.apply(Op::BeginRestore).is_none() {
            return false;
        }
        restore();
        let _ = self.apply(Op::EndRestore);
        true
    }

    /// Take the lease for a fatal exit: `Some(true)` from `RAW` (the caller
    /// restores everything), `Some(false)` from a restore in progress (the
    /// caller restores the modes again; the bytes are being written), `None`
    /// when nothing is raw.
    pub(crate) fn fatal(&self) -> Option<bool> {
        self.apply(Op::Fatal).map(|from| from == RAW)
    }
}

/// Data guarded by the lease (see the module docs for who may touch it).
pub(crate) struct Slot<T>(UnsafeCell<T>);

// SAFETY: access follows the lease protocol: written only by the `CLAIMED`
// holder (no reader exists: readers need `RESTORING`/`FATAL`, entered only
// from `RAW`, which the holder publishes after writing), read only under
// `RESTORING`/`FATAL`, which never return to `FREE` while reading.
unsafe impl<T: Send> Sync for Slot<T> {}

impl<T> Slot<T> {
    pub(crate) const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }

    /// # Safety
    /// The caller holds the lease in `CLAIMED`.
    pub(crate) unsafe fn set(&self, v: T) {
        // SAFETY: the caller is the only accessor (lease `CLAIMED`).
        unsafe { *self.0.get() = v };
    }

    /// # Safety
    /// The caller moved the lease from `RAW` to `RESTORING` or `FATAL`, or
    /// holds it in `CLAIMED`/`RAW` itself (the session owner).
    pub(crate) unsafe fn get(&self) -> &T {
        // SAFETY: no writer exists in those states (see above).
        unsafe { &*self.0.get() }
    }
}
