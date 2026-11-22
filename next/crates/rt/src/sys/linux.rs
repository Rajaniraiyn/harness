//! Linux / Android: registrations in the one epoll set, timerfd timers, a thread per job,
//! and `block_on` parked in `epoll_wait`. Phase 0 minimal; U2 adds the signal pipe, QoS
//! knobs, timer slack and shared driving between concurrent `block_on` calls.

use std::{
    future::Future,
    io,
    num::NonZeroU32,
    os::fd::{AsFd, BorrowedFd, RawFd},
    pin::pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Instant,
};

use rustix::{
    event::epoll::{self, EventData, EventFlags},
    time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec},
};

use super::Callback;

mod work;
use crate::{Interest, Qos, epoll::Driver, epoll::Entry};
pub(crate) use work::submit;

pub(crate) type Raw = RawFd;

/// A one-shot registration of one fd, added to the set on its first arm.
pub(crate) struct WaitReg {
    driver: &'static Driver,
    fd: RawFd,
    flags: EventFlags,
    added: AtomicBool,
    entry: Box<Entry>,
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
        } | EventFlags::ONESHOT;
        let entry = Box::new(Entry {
            on_event: callback,
            timer: None,
        });
        Ok(WaitReg {
            driver,
            fd,
            flags,
            added: AtomicBool::new(false),
            entry,
        })
    }

    fn data(&self) -> EventData {
        EventData::new_u64(std::ptr::from_ref::<Entry>(&self.entry) as u64)
    }

    fn source(&self) -> BorrowedFd<'_> {
        // SAFETY: the fd is owned by the `Wait` next to this registration and outlives it
        // (fields drop in order: the registration first).
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }

    pub(crate) fn arm(&self) {
        let epoll = self.driver.epoll();
        let result = if self.added.swap(true, Ordering::AcqRel) {
            epoll::modify(epoll, self.source(), self.data(), self.flags)
        } else {
            epoll::add(epoll, self.source(), self.data(), self.flags)
        };
        // An fd the kernel cannot poll (a regular file) is always ready: report it so.
        if result.is_err() {
            (self.entry.on_event)();
        }
    }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        if *self.added.get_mut() {
            // Never added, or already gone with its fd: nothing to remove.
            let _ = epoll::delete(self.driver.epoll(), self.source());
        }
        drop(self.driver.lock());
    }
}

/// A timerfd, level-triggered in the set; `dispatch` drains it before the callback.
pub(crate) struct TimerReg {
    driver: &'static Driver,
    entry: Box<Entry>,
}

impl TimerReg {
    pub(crate) fn new(_qos: Qos, callback: Callback) -> io::Result<Self> {
        let driver = crate::epoll::driven()?;
        let fd = rustix::time::timerfd_create(
            TimerfdClockId::Monotonic,
            TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
        )?;
        let entry = Box::new(Entry {
            on_event: callback,
            timer: Some(fd),
        });
        let reg = TimerReg { driver, entry };
        epoll::add(driver.epoll(), reg.fd(), reg.data(), EventFlags::IN)?;
        Ok(reg)
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.entry
            .timer
            .as_ref()
            .map(AsFd::as_fd)
            .expect("a timer entry owns its timerfd")
    }

    fn data(&self) -> EventData {
        EventData::new_u64(std::ptr::from_ref::<Entry>(&self.entry) as u64)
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
        // Settime on a valid timerfd with a valid value cannot fail.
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
        drop(self.driver.lock());
    }
}

/// Wakes a `block_on` thread blocked in `epoll_wait` (through the set's eventfd).
struct Signal {
    driver: &'static Driver,
    notified: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.notified.swap(true, Ordering::AcqRel) {
            self.driver.wake();
        }
    }
}

/// Serializes `block_on` calls until U2 shares the driving.
static DRIVING: Mutex<()> = Mutex::new(());

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let driver = match crate::epoll::claim_for_block_on() {
        Ok(Some(driver)) => driver,
        Ok(None) => panic!("rt::block_on: an embedder drives the epoll set (rt::epoll::claim)"),
        Err(error) => panic!("rt::block_on: {error}"),
    };
    let _driving = DRIVING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut future = pin!(future);
    let signal = Arc::new(Signal {
        driver,
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    let budget = NonZeroU32::new(256).expect("256 is not zero");
    let set = driver.fd();
    loop {
        signal.notified.store(false, Ordering::Release);
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        while !signal.notified.load(Ordering::Acquire) {
            let mut fds = [rustix::event::PollFd::new(
                &set,
                rustix::event::PollFlags::IN,
            )];
            // EINTR only means "look again".
            let _ = rustix::event::poll(&mut fds, None);
            driver.dispatch(budget);
        }
    }
}
