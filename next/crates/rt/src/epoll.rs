//! Linux / Android: the one process epoll set, driven by exactly one party.
//!
//! Linux has no callback API for readiness, so somebody must wait on the set and run
//! its callbacks. [`block_on`](crate::block_on) does it for the CLI and tests. An embedder
//! with its own loop claims the set instead and polls [`Driver::fd`] there:
//!
//! - tokio: wrap the fd in `AsyncFd` and call [`Driver::dispatch`] when it is readable
//!   (`examples/tokio_asyncfd.rs`; `AsyncFd` is edge-triggered, so dispatch again before
//!   `clear_ready` whenever the return reaches the budget);
//! - glib / Qt / `ALooper`: add the fd as a source with a callback that dispatches.
//!
//! The epoll fd nests: it is readable exactly when the set has ready events. Without a
//! live driver (no claim, or a `block_on` claim while no `block_on` runs), creating a
//! [`Wait`](crate::Wait), [`Ready`](crate::Ready) or [`Timer`](crate::Timer) fails with
//! `Unsupported` ("rt epoll set has no driver"): fail fast, never a fallback thread,
//! never a hang.

use std::{
    cell::Cell,
    io,
    mem::MaybeUninit,
    num::NonZeroU32,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{
        Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
};

use rustix::{
    event::{EventfdFlags, epoll},
    io::Errno,
};

/// The process's epoll set: the epoll fd, plus an eventfd that wakes a parked
/// [`block_on`](crate::block_on) from another thread.
pub struct Driver {
    epoll: OwnedFd,
    wake: OwnedFd,
    /// Held while a batch of callbacks runs. A registration dropped on another thread
    /// takes it once after unregistering, so no callback sees freed state.
    dispatching: Mutex<()>,
    /// Entries unregistered inside a callback: freed when the batch ends.
    #[expect(
        clippy::vec_box,
        reason = "an entry's address is its event data until the batch ends"
    )]
    retired: Mutex<Vec<Box<Entry>>>,
}

/// One registration's callback state; its address is the epoll event data.
pub(crate) struct Entry {
    pub(crate) on_event: Box<dyn Fn() + Send + Sync>,
    /// A timerfd to drain before the callback (timers); `None` for waits.
    pub(crate) timer: Option<OwnedFd>,
    /// Waits: armed and not yet fired (an `EPOLLHUP` before the first arm is ignored).
    pub(crate) armed: AtomicBool,
    /// Unregistered inside this batch: later events for it are skipped.
    pub(crate) dead: AtomicBool,
}

impl Entry {
    #[expect(
        clippy::unnecessary_box_returns,
        reason = "the box's address is the event data"
    )]
    pub(crate) fn new(on_event: Box<dyn Fn() + Send + Sync>, timer: Option<OwnedFd>) -> Box<Self> {
        Box::new(Entry {
            on_event,
            timer,
            armed: AtomicBool::new(false),
            dead: AtomicBool::new(false),
        })
    }

    /// The epoll event data naming this entry.
    pub(crate) fn data(&self) -> epoll::EventData {
        epoll::EventData::new_u64(std::ptr::from_ref(self) as u64)
    }
}

/// The event data of the driver's own eventfd.
const WAKE: u64 = 0;

const UNCLAIMED: u8 = 0;
const EMBEDDER: u8 = 1;
const BLOCK_ON: u8 = 2;
static CLAIM: AtomicU8 = AtomicU8::new(UNCLAIMED);
/// `block_on` calls running now (the set is driven only while one runs).
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static SET: OnceLock<Result<Driver, io::ErrorKind>> = OnceLock::new();

thread_local! {
    /// This thread is inside `Driver::dispatch`.
    static DISPATCHING: Cell<bool> = const { Cell::new(false) };
}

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
/// embedder drives it. Counts the caller as active until the guard drops.
pub(crate) fn enter_block_on() -> io::Result<Option<(&'static Driver, Active)>> {
    let driver = set()?;
    match CLAIM.compare_exchange(UNCLAIMED, BLOCK_ON, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) | Err(BLOCK_ON) => {
            ACTIVE.fetch_add(1, Ordering::AcqRel);
            Ok(Some((driver, Active)))
        }
        Err(_) => Ok(None),
    }
}

/// One running `block_on`.
pub(crate) struct Active;

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The set to register with, when somebody drives it now.
pub(crate) fn driven() -> io::Result<&'static Driver> {
    let live = match CLAIM.load(Ordering::Acquire) {
        EMBEDDER => true,
        BLOCK_ON => ACTIVE.load(Ordering::Acquire) > 0,
        _ => false,
    };
    if !live {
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
            retired: Mutex::new(Vec::new()),
        })
    }

    /// The epoll fd: readable when [`dispatch`](Driver::dispatch) has work. Register it
    /// with the host loop for readability.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }

    /// Runs due callbacks (waits, timers, curl sockets), at most `budget` of them, without
    /// blocking; returns how many ran.
    ///
    /// A return below `budget` means a last look at the set found it empty; a return of
    /// `budget` may leave more ready, and the fd stays readable while any remain. An
    /// edge-triggered host (tokio's `AsyncFd`) must therefore dispatch again before
    /// clearing its readiness whenever the return reaches `budget`.
    ///
    /// Callbacks may create and drop registrations, their own included: a drop inside a
    /// callback unregisters at once and frees when the batch ends. A callback must not
    /// call `dispatch` itself. Any thread may call it; calls take turns.
    pub fn dispatch(&self, budget: NonZeroU32) -> u32 {
        let (ran, retired) = self.run(budget.get());
        // Freed outside the lock: dropping a callback may drop registrations in turn.
        drop(retired);
        ran
    }

    /// One locked pass over the ready events, and the entries it retired. The lock is held
    /// from before `epoll_wait` until the callbacks return: that is what lets `retire` free
    /// an entry no event can name any more. The retired list is taken under that same
    /// lock, so one pass never frees what another pass's running batch still has events
    /// for. (A pass that unwinds leaves its list for the next one.)
    #[expect(clippy::vec_box, reason = "see `Driver::retired`")]
    fn run(&self, budget: u32) -> (u32, Vec<Box<Entry>>) {
        const BATCH: usize = 64;
        let _batch = self.lock();
        let _dispatching = Dispatching(DISPATCHING.replace(true));
        // On the stack, no allocation per batch. (rustix reads a `&mut Vec` as a slice of its
        // length, not its capacity: an empty Vec would receive nothing.)
        let mut buffer = [const { MaybeUninit::<epoll::Event>::uninit() }; BATCH];
        let zero = rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut ran = 0;
        // Stale events (see `handle`) cost no budget, and a callback may ready more events
        // after a batch was fetched: only a probe that returns no event proves the set empty.
        while ran < budget {
            let cap = BATCH.min((budget - ran) as usize);
            let events = match epoll::wait(&self.epoll, &mut buffer[..cap], Some(&zero)) {
                Ok((events, _)) => events,
                Err(Errno::INTR) => continue,
                Err(_) => break, // the set is unusable: nothing more to run
            };
            if events.is_empty() {
                break;
            }
            for event in &*events {
                ran += u32::from(self.handle(event.data.u64()));
            }
        }
        (ran, std::mem::take(&mut *self.retired()))
    }

    /// Runs the callback one event names; whether one ran (a stale event runs none).
    fn handle(&self, data: u64) -> bool {
        if data == WAKE {
            let mut count = [0; 8];
            // A failed read only means another dispatch already drained it.
            let _ = rustix::io::read(&self.wake, &mut count);
            return false;
        }
        // SAFETY: `data` names a live `Entry`: a registration dropped on another thread
        // unregisters and then waits for this batch (`dispatching`) before freeing; one
        // dropped inside this batch is only retired, freed after it.
        let entry = unsafe { &*(data as *const Entry) };
        if entry.dead.load(Ordering::Acquire) {
            return false;
        }
        if let Some(timer) = &entry.timer {
            let mut expirations = [0; 8];
            if rustix::io::read(timer, &mut expirations).is_err() {
                return false; // re-set or cancelled since it fired: a stale event
            }
        } else if !entry.armed.swap(false, Ordering::AcqRel) {
            return false; // a hang-up reported before the first arm
        }
        (entry.on_event)();
        true
    }

    /// Frees an unregistered entry once no callback can still see it.
    pub(crate) fn retire(&self, entry: Box<Entry>) {
        if DISPATCHING.get() {
            entry.dead.store(true, Ordering::Release);
            self.retired().push(entry);
        } else {
            drop(self.lock());
            drop(entry);
        }
    }

    /// Wakes a thread parked on this set (a [`block_on`](crate::block_on) in `poll`).
    pub(crate) fn wake(&self) {
        // A full counter already guarantees a pending wake.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }

    pub(crate) fn epoll(&self) -> BorrowedFd<'_> {
        self.epoll.as_fd()
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.dispatching
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[expect(clippy::vec_box, reason = "see `Driver::retired`")]
    fn retired(&self) -> MutexGuard<'_, Vec<Box<Entry>>> {
        self.retired.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Restores this thread's `DISPATCHING` flag when a batch ends, also on unwind.
struct Dispatching(bool);

impl Drop for Dispatching {
    fn drop(&mut self) {
        DISPATCHING.set(self.0);
    }
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("epoll", &self.epoll)
            .finish_non_exhaustive()
    }
}
