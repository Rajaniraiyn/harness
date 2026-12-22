//! epoll reactor: one lazily started `rt-epoll` thread per process.
//!
//! Edge-triggered registrations never disarm, so [`IoSource::arm`] is a
//! no-op. Registrations are keyed by a slab token (`generation << 32 |
//! index`) in `epoll_event.u64`, never by fd, so a stale event for a closed
//! or reused fd cannot reach another registration. The timer drivers'
//! timerfds share the epoll set under reserved tokens at the top of the
//! token space, as does an eventfd for [`launch`].
//!
//! Every waker call is [`contain`]ed: one panicking waker neither stops this
//! thread (every registration's only event source) nor costs other wakes.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;

use qos::Qos;
use rustix::buffer::spare_capacity;
use rustix::event::epoll::{self, EventData, EventFlags};
use rustix::event::{EventfdFlags, eventfd};
use rustix::io::Errno;

use crate::io::ready_bits;
use crate::platform::{Interest, IoSource, RegReady};
use crate::task::contain;

/// POSIX file descriptor.
pub(crate) type RawIo = RawFd;
/// The descriptor a registration owns.
pub(crate) type OwnedIo = OwnedFd;

/// The reactor only drains events, calls wakers and creates threads.
const REACTOR_STACK: usize = 64 << 10;
/// Events per `epoll_wait`.
const EVENTS: usize = 64;
/// epoll token of the [`launch`] eventfd (below the timer tokens).
const LAUNCH_TOKEN: u64 = u64::MAX - 8;

/// A thread-creating job for the epoll thread.
pub(super) type Launch = Box<dyn FnOnce() + Send>;

/// One owned fd in the process epoll set (closed after its `EPOLL_CTL_DEL`).
#[derive(Debug)]
pub(crate) struct OsIo {
    fd: OwnedFd,
    token: u64,
}

impl IoSource for OsIo {
    fn new(fd: OwnedIo, interest: Interest, ready: &Arc<RegReady>, _qos: Qos) -> io::Result<Self> {
        let r = reactor()?;
        let token = r.slab().insert(Arc::clone(ready));
        if let Err(e) = r.add(fd.as_fd(), interest_to_events(interest), token) {
            let ours = r.slab().remove(token);
            drop(ours);
            return Err(e);
        }
        Ok(Self { fd, token })
    }

    fn raw(&self) -> RawIo {
        self.fd.as_raw_fd()
    }

    fn arm(&self, _interest: Interest) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for OsIo {
    fn drop(&mut self) {
        if let Ok(r) = reactor() {
            // DEL before freeing the token; the fd closes after this body.
            let _ = epoll::delete(&r.epfd, &self.fd);
            // The slab's count may be the cell's last: its wakers drop after
            // the guard (their drop may register again).
            let last = r.slab().remove(self.token);
            drop(last);
        }
    }
}

pub(super) struct Reactor {
    /// The `rt-epoll` thread was started (or is being started).
    started: AtomicBool,
    epfd: OwnedFd,
    slab: Mutex<Slab>,
    /// Signals queued [`launch`] jobs.
    launch_fd: OwnedFd,
    launches: Mutex<Vec<Launch>>,
}

/// Registrations by token. A slot whose generation is spent is retired
/// rather than reused, so a stale token never matches again and no token
/// reaches the reserved range above [`MAX_TOKEN`].
#[derive(Default)]
pub(super) struct Slab {
    entries: Vec<(u32, Option<Arc<RegReady>>)>,
    free: Vec<u32>,
}

/// The last generation a slot is used with (retired after it).
const LAST_GENERATION: u32 = u32::MAX - 1;
/// The largest slab token; the reserved ones are above it.
const MAX_TOKEN: u64 = (LAST_GENERATION as u64) << 32 | u32::MAX as u64;
const _: () = assert!(
    MAX_TOKEN < LAUNCH_TOKEN && (crate::time::CLASSES as u64) <= u64::MAX - LAUNCH_TOKEN,
    "rt: reserved epoll tokens overlap"
);

impl Slab {
    /// # Panics
    /// With more than 2^32 live registrations.
    pub(super) fn insert(&mut self, ready: Arc<RegReady>) -> u64 {
        let idx = self.free.pop().unwrap_or_else(|| {
            self.entries.push((0, None));
            u32::try_from(self.entries.len() - 1).expect("rt: epoll slab full")
        });
        let entry = &mut self.entries[idx as usize];
        entry.1 = Some(ready);
        (u64::from(entry.0) << 32) | u64::from(idx)
    }

    pub(super) fn get(&self, token: u64) -> Option<&Arc<RegReady>> {
        let (_, ready) = self
            .entries
            .get((token as u32) as usize)
            .filter(|(g, _)| *g == (token >> 32) as u32)?;
        ready.as_ref()
    }

    /// Free `token`'s slot; returns its cell for the caller to drop once the
    /// slab lock is released.
    #[must_use = "drop the cell outside the slab lock"]
    pub(super) fn remove(&mut self, token: u64) -> Option<Arc<RegReady>> {
        let idx = token as u32;
        let entry = self
            .entries
            .get_mut(idx as usize)
            .filter(|e| e.0 == (token >> 32) as u32)?;
        let ready = entry.1.take()?;
        if entry.0 < LAST_GENERATION {
            entry.0 += 1;
            self.free.push(idx);
        }
        Some(ready)
    }
}

/// Process reactor; the epoll thread starts with the first use.
pub(super) fn reactor() -> io::Result<&'static Reactor> {
    static R: OnceLock<Result<Reactor, Errno>> = OnceLock::new();
    let r = R
        .get_or_init(Reactor::new)
        .as_ref()
        .map_err(|&e| io::Error::from(e))?;
    if !r.started.load(Ordering::Acquire) {
        r.start()?;
    }
    Ok(r)
}

/// Run `job` (which creates a thread) on the epoll thread, so the new thread
/// starts in its class rather than the caller's. Returns `job` if there is
/// no epoll thread to run it.
pub(super) fn launch(job: Launch) -> Result<(), Launch> {
    let Ok(r) = reactor() else {
        return Err(job);
    };
    r.launches
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(job);
    // Fails only when the counter would overflow: a wake is pending anyway.
    let _ = rustix::io::write(&r.launch_fd, &1u64.to_ne_bytes());
    Ok(())
}

impl Reactor {
    /// Start the `rt-epoll` thread, once; a failed start leaves it to the
    /// next caller, which gets the error meanwhile. It inherits the class of
    /// its creator: one this crate never moved (workers start it first).
    #[cold]
    fn start(&'static self) -> io::Result<()> {
        if self
            .started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let spawned = thread::Builder::new()
            .name("rt-epoll".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || self.run());
        spawned
            .map(drop)
            .inspect_err(|_| self.started.store(false, Ordering::Release))
    }

    fn new() -> Result<Self, Errno> {
        let r = Self {
            started: AtomicBool::new(false),
            epfd: epoll::create(epoll::CreateFlags::CLOEXEC)?,
            slab: Mutex::new(Slab::default()),
            launch_fd: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?,
            launches: Mutex::new(Vec::new()),
        };
        epoll::add(
            &r.epfd,
            &r.launch_fd,
            EventData::new_u64(LAUNCH_TOKEN),
            EventFlags::IN | EventFlags::ET,
        )?;
        Ok(r)
    }

    /// Run the queued [`launch`] jobs.
    fn run_launches(&self) {
        let _ = rustix::io::read(&self.launch_fd, &mut [0u8; 8]);
        let jobs =
            std::mem::take(&mut *self.launches.lock().unwrap_or_else(PoisonError::into_inner));
        for job in jobs {
            contain(job);
        }
    }

    fn slab(&self) -> MutexGuard<'_, Slab> {
        self.slab.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add `fd` to the epoll set under `token`.
    pub(super) fn add(&self, fd: BorrowedFd<'_>, flags: EventFlags, token: u64) -> io::Result<()> {
        Ok(epoll::add(
            &self.epfd,
            fd,
            EventData::new_u64(token),
            flags,
        )?)
    }

    fn run(&self) -> ! {
        let mut events: Vec<epoll::Event> = Vec::with_capacity(EVENTS);
        let mut fire: Vec<(Arc<RegReady>, u8)> = Vec::new();
        loop {
            events.clear();
            match epoll::wait(&self.epfd, spare_capacity(&mut events), None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => panic!("rt: epoll_wait failed: {e}"),
            }
            let mut timers = 0u8;
            let mut launches = false;
            {
                let slab = self.slab();
                for ev in &events {
                    let (token, bits) = (ev.data.u64(), ev.flags);
                    if token == LAUNCH_TOKEN {
                        launches = true;
                    } else if let Some(i) = super::timerfd::driver_index(token) {
                        timers |= 1 << i;
                    } else if let Some(r) = slab.get(token) {
                        fire.push((Arc::clone(r), events_to_ready(bits)));
                    }
                }
            }
            // Wake outside the slab lock: wakers may (de)register. One lane
            // lock per batch of woken tasks, not per event.
            crate::runtime::batch_wakes(|| {
                for (i, driver) in crate::time::DRIVERS.iter().enumerate() {
                    if timers & (1 << i) != 0 {
                        contain(|| driver.fire());
                    }
                }
                for (r, bits) in fire.drain(..) {
                    // The last count of `r` drops wakers too: inside the boundary.
                    contain(move || r.mark(bits, 0));
                }
            });
            if launches {
                self.run_launches();
            }
        }
    }
}

fn interest_to_events(interest: Interest) -> EventFlags {
    let mut e = EventFlags::ET | EventFlags::RDHUP;
    if interest.contains(Interest::READABLE) {
        e |= EventFlags::IN;
    }
    if interest.contains(Interest::WRITABLE) {
        e |= EventFlags::OUT;
    }
    e
}

fn events_to_ready(events: EventFlags) -> u8 {
    let mut bits = 0u8;
    if events.intersects(EventFlags::IN | EventFlags::RDHUP) {
        bits |= ready_bits::READABLE;
    }
    if events.contains(EventFlags::OUT) {
        bits |= ready_bits::WRITABLE;
    }
    if events.intersects(EventFlags::ERR | EventFlags::HUP) {
        bits |= ready_bits::BOTH;
    }
    bits
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::{
        Arc, EventFlags, Interest, LAST_GENERATION, MAX_TOKEN, RegReady, Slab, events_to_ready,
        ready_bits, thread,
    };

    fn cell() -> Arc<RegReady> {
        Arc::new(RegReady::new(Interest::READ_WRITE))
    }

    #[test]
    fn slab_tokens_are_generational() {
        let mut s = Slab::default();
        let a = s.insert(cell());
        assert!(s.remove(a).is_some(), "removed");
        assert!(s.remove(a).is_none(), "once");
        let b = s.insert(cell());
        assert_ne!(a, b, "reused slot gets a new token");
        assert!(s.get(a).is_none(), "stale token");
        assert!(s.get(b).is_some(), "live token");
    }

    /// Random insert/remove churn: a stale token never resolves, live ones do.
    #[test]
    fn slab_churn_never_resolves_a_stale_token() {
        let mut s = Slab::default();
        let mut live: Vec<u64> = Vec::new();
        let mut dead: Vec<u64> = Vec::new();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let rounds = if cfg!(miri) { 200 } else { 20_000 };
        for _ in 0..rounds {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if !x.is_multiple_of(3) || live.is_empty() {
                live.push(s.insert(cell()));
            } else {
                let t = live.swap_remove((x as usize / 3) % live.len());
                assert!(s.remove(t).is_some(), "live token removes");
                dead.push(t);
            }
            assert!(
                live.iter().all(|&t| t <= MAX_TOKEN),
                "below the reserved tokens"
            );
        }
        assert!(
            dead.iter().all(|&t| s.get(t).is_none()),
            "stale tokens never resolve"
        );
        assert!(
            live.iter().all(|&t| s.get(t).is_some()),
            "live tokens resolve"
        );
    }

    #[test]
    fn spent_slots_retire() {
        let mut s = Slab::default();
        let a = s.insert(cell());
        s.entries[0].0 = LAST_GENERATION;
        let last = (u64::from(LAST_GENERATION) << 32) | (a & 0xffff_ffff);
        assert!(s.remove(last).is_some(), "the last generation is used");
        assert!(s.free.is_empty(), "and the slot retired");
        let b = s.insert(cell());
        assert_ne!(b as u32, a as u32, "a fresh slot");
        assert!(
            last <= MAX_TOKEN && b <= MAX_TOKEN,
            "below the reserved tokens"
        );
    }

    /// A cell whose last count is the slab's drops after the slab lock: a
    /// waker dropped with it may register again.
    #[test]
    #[cfg_attr(miri, ignore = "epoll")]
    fn last_cell_drops_outside_the_slab_lock() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::task::{Context, Wake, Waker};

        fn registered() -> (crate::Registration, UnixStream) {
            let (a, b) = UnixStream::pair().unwrap();
            a.set_nonblocking(true).unwrap();
            (
                crate::Registration::new(OwnedFd::from(a), Interest::READABLE).unwrap(),
                b,
            )
        }
        struct Reregister;
        #[expect(clippy::manual_noop_waker, reason = "its drop is the point")]
        impl Wake for Reregister {
            fn wake(self: Arc<Self>) {}
        }
        impl Drop for Reregister {
            fn drop(&mut self) {
                drop(registered());
            }
        }
        let (reg, _peer) = registered();
        let waker = Waker::from(Arc::new(Reregister));
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            assert!(
                reg.poll_ready(&mut Context::from_waker(&waker), Interest::READABLE)
                    .is_pending(),
                "pending"
            );
            drop(waker);
            drop(reg);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("a waker dropped under the slab lock deadlocked");
    }

    #[test]
    fn err_hup_wake_both() {
        assert_eq!(events_to_ready(EventFlags::HUP), ready_bits::BOTH, "hup");
        assert_eq!(events_to_ready(EventFlags::ERR), ready_bits::BOTH, "err");
        assert_eq!(
            events_to_ready(EventFlags::RDHUP),
            ready_bits::READABLE,
            "rdhup"
        );
        assert_eq!(
            events_to_ready(EventFlags::OUT),
            ready_bits::WRITABLE,
            "out"
        );
    }
}
