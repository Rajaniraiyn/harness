//! Linux / Android: registrations in the one epoll set, timerfd timers, a thread per job,
//! and `block_on` parked on the set. Phase 0 minimal; U2 adds the signal pipe, QoS knobs
//! and timer slack.

use std::{
    cell::Cell,
    future::Future,
    io,
    num::NonZeroU32,
    os::fd::{AsFd, BorrowedFd, RawFd},
    pin::pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::Instant,
};

use rustix::{
    event::epoll::{self, EventFlags},
    io::Errno,
    time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec},
};

use super::Callback;
use crate::{
    Interest, Qos,
    epoll::{Driver, Entry},
};

mod work;
pub(crate) use work::submit;

pub(crate) type Raw = RawFd;

/// A one-shot registration of one fd: added (disabled) at creation, enabled per arm.
pub(crate) struct WaitReg {
    driver: &'static Driver,
    fd: RawFd,
    flags: EventFlags,
    entry: Option<Box<Entry>>,
}

impl WaitReg {
    pub(crate) fn new(
        fd: RawFd,
        interest: Interest,
        _qos: Qos,
        callback: Callback,
    ) -> io::Result<Self> {
        let driver = crate::epoll::driven()?;
        let flags = match interest {
            Interest::Read => EventFlags::IN | EventFlags::RDHUP,
            Interest::Write => EventFlags::OUT,
            Interest::ReadWrite => EventFlags::IN | EventFlags::RDHUP | EventFlags::OUT,
        } | EventFlags::ONESHOT;
        let reg = WaitReg {
            driver,
            fd,
            flags,
            entry: Some(Entry::new(callback, None)),
        };
        // Disabled until the first arm; errors surface here, not as readiness.
        match epoll::add(
            driver.epoll(),
            reg.source(),
            reg.entry().data(),
            EventFlags::ONESHOT,
        ) {
            Ok(()) => Ok(reg),
            Err(Errno::PERM) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "rt: epoll cannot poll this fd (a regular file? use rt::work)",
            )),
            Err(errno) => Err(errno.into()),
        }
    }

    fn entry(&self) -> &Entry {
        self.entry.as_deref().expect("the entry lives until drop")
    }

    fn source(&self) -> BorrowedFd<'_> {
        // SAFETY: the fd is owned by the `Wait` next to this registration and outlives it
        // (fields drop in order: the registration first).
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    pub(crate) fn arm(&self) -> io::Result<()> {
        let entry = self.entry();
        entry.armed.store(true, Ordering::Release);
        epoll::modify(self.driver.epoll(), self.source(), entry.data(), self.flags)
            .map_err(Into::into)
    }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        // Already gone with its fd only if the owner closed it early: nothing to remove.
        let _ = epoll::delete(self.driver.epoll(), self.source());
        if let Some(entry) = self.entry.take() {
            self.driver.retire(entry);
        }
    }
}

/// A timerfd, level-triggered in the set; `dispatch` drains it before the callback.
pub(crate) struct TimerReg {
    driver: &'static Driver,
    entry: Option<Box<Entry>>,
}

impl TimerReg {
    pub(crate) fn new(_qos: Qos, callback: Callback) -> io::Result<Self> {
        let driver = crate::epoll::driven()?;
        let fd = rustix::time::timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )?;
        let reg = TimerReg {
            driver,
            entry: Some(Entry::new(callback, Some(fd))),
        };
        epoll::add(driver.epoll(), reg.fd(), reg.entry().data(), EventFlags::IN)?;
        Ok(reg)
    }

    fn entry(&self) -> &Entry {
        self.entry.as_deref().expect("the entry lives until drop")
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.entry()
            .timer
            .as_ref()
            .map(AsFd::as_fd)
            .expect("a timer entry owns its timerfd")
    }

    fn arm(&self, value: Timespec) {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let spec = Itimerspec {
            it_interval: zero,
            it_value: value,
        };
        // Settime on a valid timerfd with a normalized value cannot fail.
        let _ = rustix::time::timerfd_settime(self.fd(), TimerfdTimerFlags::empty(), &spec);
    }

    pub(crate) fn set(&self, at: Instant) {
        let delay = at.saturating_duration_since(Instant::now());
        // A zero value disarms a timerfd: a due deadline fires after 1 ns instead.
        let delay = delay.max(std::time::Duration::from_nanos(1));
        self.arm(Timespec {
            tv_sec: delay.as_secs().try_into().unwrap_or(i64::MAX),
            tv_nsec: delay.subsec_nanos().into(),
        });
    }

    pub(crate) fn cancel(&self) {
        self.arm(Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        });
    }
}

impl Drop for TimerReg {
    fn drop(&mut self) {
        let _ = epoll::delete(self.driver.epoll(), self.fd());
        if let Some(entry) = self.entry.take() {
            self.driver.retire(entry);
        }
    }
}

/// One `block_on` thread's waker: a flag, an unpark, and (while this thread leads, parked
/// in `poll` on the set) the set's eventfd.
struct Signal {
    driver: &'static Driver,
    thread: Thread,
    notified: AtomicBool,
    leading: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // SeqCst pairs with `wait`'s store of `leading` then load of `notified`: one of the
        // two sides always sees the other (no wake lost between "lead" and "poll").
        if self.notified.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.leading.load(Ordering::SeqCst) {
            if thread::current().id() != self.thread.id() {
                self.driver.wake();
            }
        } else {
            self.thread.unpark();
        }
    }
}

/// Held by the one `block_on` thread that waits on the set and dispatches (the leader).
static LEADER: Mutex<()> = Mutex::new(());
/// `block_on` threads parked while another leads; the leader unparks them when it stops.
static FOLLOWERS: Mutex<Vec<Thread>> = Mutex::new(Vec::new());

thread_local! {
    static IN_BLOCK_ON: Cell<bool> = const { Cell::new(false) };
}

fn followers() -> MutexGuard<'static, Vec<Thread>> {
    FOLLOWERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Clears the nesting flag on exit, also on unwind.
struct Nested;

impl Drop for Nested {
    fn drop(&mut self) {
        IN_BLOCK_ON.set(false);
    }
}

/// Concurrent calls share the set leader / follower style: one leads (waits in `poll` on
/// the set and dispatches every callback), the others park until woken or until the
/// leader steps down, when one of them takes over.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    assert!(
        !IN_BLOCK_ON.replace(true),
        "rt::block_on: nested block_on on one thread would deadlock"
    );
    let _nested = Nested;
    let (driver, _active) = match crate::epoll::enter_block_on() {
        Ok(Some(entered)) => entered,
        Ok(None) => panic!("rt::block_on: an embedder drives the epoll set (rt::epoll::claim)"),
        Err(error) => panic!("rt::block_on: {error}"),
    };
    let mut future = pin!(future);
    let signal = Arc::new(Signal {
        driver,
        thread: thread::current(),
        notified: AtomicBool::new(false),
        leading: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    loop {
        signal.notified.store(false, Ordering::Release);
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        wait(&signal);
    }
}

/// Returns once `signal` is notified: leading the set if nobody does, else parked.
fn wait(signal: &Signal) {
    let budget = const { NonZeroU32::new(256).expect("256 is not zero") };
    while !signal.notified.load(Ordering::Acquire) {
        // Listed before trying, so a leader stepping down in between still unparks us.
        followers().push(thread::current());
        let lead = LEADER.try_lock();
        if let Ok(leading) = lead {
            followers().retain(|t| t.id() != signal.thread.id());
            signal.leading.store(true, Ordering::SeqCst);
            let set = signal.driver.fd();
            while !signal.notified.load(Ordering::SeqCst) {
                let mut fds = [rustix::event::PollFd::new(
                    &set,
                    rustix::event::PollFlags::IN,
                )];
                // EINTR only means "look again".
                let _ = rustix::event::poll(&mut fds, None);
                signal.driver.dispatch(budget);
            }
            signal.leading.store(false, Ordering::SeqCst);
            drop(leading);
            for follower in followers().iter() {
                follower.unpark();
            }
        } else {
            drop(lead);
            if !signal.notified.load(Ordering::Acquire) {
                thread::park();
            }
            followers().retain(|t| t.id() != signal.thread.id());
        }
    }
}

/// Applies `qos` to the calling thread (the `rt::qos` table).
pub(crate) fn set_qos(qos: Qos) -> io::Result<()> {
    todo!("U2: the per-OS knob table")
}
