//! Linux / Android: the one process epoll set, driven by exactly one party.
//!
//! Linux has no callback API for readiness, so somebody must wait on the set and run
//! its callbacks. [`block_on`](crate::block_on) does it for the CLI and tests. An embedder
//! with its own loop claims the set instead and polls [`Driver::fd`] there:
//!
//! - tokio: wrap the fd in `AsyncFd` and call [`Driver::dispatch`] when it is readable;
//! - glib / Qt / `ALooper`: add the fd as a source with a callback that dispatches.
//!
//! The epoll fd nests: it is readable exactly when the set has ready events. Without a
//! driver, creating a [`Wait`](crate::Wait), [`Ready`](crate::Ready) or
//! [`Timer`](crate::Timer) fails with `Unsupported` ("rt epoll set has no driver"): fail
//! fast, never a fallback thread, never a hang.

use std::{
    io,
    num::NonZeroU32,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{
        Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU8, Ordering},
    },
};

use rustix::event::{EventfdFlags, epoll};

/// The process's epoll set: the epoll fd, plus an eventfd that wakes a parked
/// [`block_on`](crate::block_on) from another thread.
pub struct Driver {
    epoll: OwnedFd,
    wake: OwnedFd,
    /// Held while a batch of callbacks runs; a dropping registration takes it once after
    /// unregistering, so no callback can see freed state.
    dispatching: Mutex<()>,
}

/// One registration's callback state; its address is the epoll event data.
pub(crate) struct Entry {
    pub(crate) on_event: Box<dyn Fn() + Send + Sync>,
    /// A timerfd to drain before the callback (timers); `None` for waits.
    pub(crate) timer: Option<OwnedFd>,
}

/// The event data of the driver's own eventfd.
const WAKE: u64 = 0;

const UNCLAIMED: u8 = 0;
const EMBEDDER: u8 = 1;
const BLOCK_ON: u8 = 2;
static CLAIM: AtomicU8 = AtomicU8::new(UNCLAIMED);
static SET: OnceLock<Result<Driver, io::ErrorKind>> = OnceLock::new();

fn set() -> io::Result<&'static Driver> {
    SET.get_or_init(|| Driver::create().map_err(|e| e.kind()))
        .as_ref()
        .map_err(|&kind| io::Error::new(kind, "rt epoll set could not be created"))
}

/// Claims the process epoll set: the first caller drives it for the process lifetime;
/// later calls (and calls after [`block_on`](crate::block_on) claimed it) get `None`.
/// `None` also when the OS refuses to create the set.
pub fn claim() -> Option<&'static Driver> {
    let driver = set().ok()?;
    CLAIM
        .compare_exchange(UNCLAIMED, EMBEDDER, Ordering::AcqRel, Ordering::Acquire)
        .ok()?;
    Some(driver)
}

/// The set for [`block_on`](crate::block_on): claims it on first use; `None` when an
/// embedder drives it.
pub(crate) fn claim_for_block_on() -> io::Result<Option<&'static Driver>> {
    let driver = set()?;
    match CLAIM.compare_exchange(UNCLAIMED, BLOCK_ON, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) | Err(BLOCK_ON) => Ok(Some(driver)),
        Err(_) => Ok(None),
    }
}

/// The set to register with, when somebody drives it.
pub(crate) fn driven() -> io::Result<&'static Driver> {
    if CLAIM.load(Ordering::Acquire) == UNCLAIMED {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rt epoll set has no driver",
        ));
    }
    set()
}

impl Driver {
    fn create() -> io::Result<Driver> {
        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        let wake = rustix::event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        epoll::add(
            &epoll,
            &wake,
            epoll::EventData::new_u64(WAKE),
            epoll::EventFlags::IN,
        )?;
        Ok(Driver {
            epoll,
            wake,
            dispatching: Mutex::new(()),
        })
    }

    /// The epoll fd: readable when [`dispatch`](Driver::dispatch) has work. Register it
    /// with the host loop for readability.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }

    /// Runs due callbacks (waits, timers, curl sockets), at most `budget` events, without
    /// blocking; returns how many callbacks ran. The fd stays readable while more remain.
    pub fn dispatch(&self, budget: NonZeroU32) -> u32 {
        const BATCH: usize = 64;
        let _batch = self.lock();
        let cap = BATCH.min(budget.get() as usize);
        let mut events: Vec<epoll::Event> = Vec::with_capacity(cap);
        let zero = rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if epoll::wait(&self.epoll, &mut events, Some(&zero)).is_err() {
            return 0;
        }
        let mut ran = 0;
        for event in &events {
            let data = event.data.u64();
            if data == WAKE {
                let mut count = [0; 8];
                // A failed read only means another dispatch already drained it.
                let _ = rustix::io::read(&self.wake, &mut count);
                continue;
            }
            // SAFETY: `data` is the address of a live `Entry`: a registration removes
            // itself from the set and then takes `dispatching` before freeing its entry,
            // and this batch holds `dispatching`.
            let entry = unsafe { &*(data as *const Entry) };
            if let Some(timer) = &entry.timer {
                let mut expirations = [0; 8];
                if rustix::io::read(timer, &mut expirations).is_err() {
                    continue; // re-set or cancelled since it fired: a stale event
                }
            }
            (entry.on_event)();
            ran += 1;
        }
        ran
    }

    /// Wakes a thread parked on this set (a [`block_on`](crate::block_on) in `epoll_wait`).
    pub(crate) fn wake(&self) {
        // A full counter already guarantees a pending wake.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }

    pub(crate) fn epoll(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }

    /// Waits for an in-flight batch of callbacks to finish (the drop fence).
    pub(crate) fn lock(&self) -> MutexGuard<'_, ()> {
        self.dispatching
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("epoll", &self.epoll)
            .finish_non_exhaustive()
    }
}
