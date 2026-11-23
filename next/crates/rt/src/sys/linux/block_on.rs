//! `block_on` on Linux / Android: concurrent calls share the one epoll set, leader /
//! follower style.
//!
//! One thread at a time is the *leader*: it waits for the set's fd to become readable and
//! dispatches every callback, whoever's future they wake. The other `block_on` threads are
//! *followers* parked on `thread::park`. Why no wake is lost and no follower is stuck:
//!
//! - **Wakes.** A wake sets `notified` first, then reaches the thread by the one way that
//!   cannot be missed: an `unpark` (the park token persists, so an `unpark` before the
//!   `park` still counts) or, while the thread leads, a write to the set's eventfd (its
//!   counter persists until dispatched, so a write before the `poll` still counts). Which
//!   way depends on `leading`; the waker's `notified` store and `leading` load, and the
//!   leader's `leading` store and `notified` load, are `SeqCst`, so at least one side sees
//!   the other: either the waker sees `leading` and writes the eventfd, or the thread sees
//!   `notified` and never waits.
//! - **Hand-over.** Leadership is the `LEADER` flag, released by the guard's `Drop` (also on
//!   unwind) *before* it unparks every member. A follower tried the flag and found it taken
//!   before that release, or it is later than it and takes it; one that failed and is about
//!   to park gets a token from the unpark, so it re-tries. Members register for the whole
//!   `block_on` call, not per wait, so the unpark cannot miss one that is between its failed
//!   try and its park, and a wait itself allocates and locks nothing.
//! - **Leader done first.** The leader returns from `wait` as soon as its own signal fires,
//!   which drops the guard: the set is never left without a successor while followers park.
//!   A leader whose future completes inside a callback it dispatched takes the same path.
//!
//! Waiting costs `poll` on the set's fd then `dispatch`'s `epoll_wait(0)`: a blocking
//! `epoll_wait` would save the `poll`, but `dispatch` must hold its lock from before the
//! wait until its callbacks return (a registration dropped on another thread fences on it),
//! and a lock held across a blocking wait would stall every such drop.

use std::{
    cell::Cell,
    future::Future,
    num::NonZeroU32,
    pin::pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

use rustix::event::{PollFd, PollFlags};

use crate::epoll::{Driver, enter_block_on};

/// One `block_on` thread's waker: a flag, plus how to reach the thread.
struct Signal {
    driver: &'static Driver,
    thread: Thread,
    notified: AtomicBool,
    /// This thread leads: it waits in `poll` on the set rather than in `park`.
    leading: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.notified.swap(true, Ordering::SeqCst) {
            return; // the thread has not looked since an earlier wake: it will
        }
        if !self.leading.load(Ordering::SeqCst) {
            self.thread.unpark();
        } else if thread::current().id() != self.thread.id() {
            // From the leader's own thread (a callback it dispatches) it is awake already.
            self.driver.wake();
        }
    }
}

/// Whether some thread leads.
static LEADER: AtomicBool = AtomicBool::new(false);
/// Every thread inside `block_on`: the leader unparks them when it steps down.
static MEMBERS: Mutex<Vec<Thread>> = Mutex::new(Vec::new());

thread_local! {
    static IN_BLOCK_ON: Cell<bool> = const { Cell::new(false) };
}

fn members() -> MutexGuard<'static, Vec<Thread>> {
    MEMBERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One thread's membership of [`MEMBERS`] and of the nesting check, for one `block_on` call.
struct Member(Thread);

impl Member {
    fn join() -> Self {
        assert!(
            !IN_BLOCK_ON.replace(true),
            "rt::block_on: nested block_on on one thread would deadlock"
        );
        let thread = thread::current();
        members().push(thread.clone());
        Member(thread)
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut members = members();
        if let Some(at) = members.iter().position(|t| t.id() == self.0.id()) {
            members.swap_remove(at);
        }
        IN_BLOCK_ON.set(false);
    }
}

/// The leadership of the set, released (and every follower unparked) on drop.
struct Lead<'a>(&'a Signal);

impl<'a> Lead<'a> {
    fn try_take(signal: &'a Signal) -> Option<Self> {
        LEADER
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        signal.leading.store(true, Ordering::SeqCst);
        Some(Lead(signal))
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        self.0.leading.store(false, Ordering::SeqCst);
        LEADER.store(false, Ordering::SeqCst);
        // After the release: a follower that failed to take it before is among these.
        for member in members().iter().filter(|t| t.id() != self.0.thread.id()) {
            member.unpark();
        }
    }
}

/// Runs `future` to completion, driving the process's epoll set whenever no other
/// `block_on` thread does.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let _member = Member::join();
    let (driver, _active) = match enter_block_on() {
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
        // Cleared before the poll: a wake during it (even from the future itself) is kept.
        signal.notified.store(false, Ordering::SeqCst);
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        wait(&signal);
    }
}

/// Returns once `signal` is notified: leading the set if nobody does, else parked.
fn wait(signal: &Signal) {
    const BUDGET: NonZeroU32 = NonZeroU32::new(256).expect("256 is not zero");
    while !signal.notified.load(Ordering::SeqCst) {
        let Some(_lead) = Lead::try_take(signal) else {
            // A stale token only costs one more trip round this loop.
            thread::park();
            continue;
        };
        let set = signal.driver.fd();
        while !signal.notified.load(Ordering::SeqCst) {
            let mut fds = [PollFd::new(&set, PollFlags::IN)];
            // An error here is EINTR: look again.
            if rustix::event::poll(&mut fds, None).is_ok() {
                signal.driver.dispatch(BUDGET);
            }
        }
    }
}
