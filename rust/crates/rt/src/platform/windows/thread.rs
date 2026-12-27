//! `std::thread`'s parking for [`crate::run`], over an event instead of an
//! address: a thread can then wait for a wake and for a kernel object (a
//! console's input) in one call. No other thread has to see the object
//! signaled and hand that on.

use std::cell::RefCell;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::null;
use std::sync::Arc;
use std::sync::atomic::{AtomicI8, Ordering};
use std::task::{Context, Poll, Waker};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

const PARKED: i8 = -1;
const EMPTY: i8 = 0;
const NOTIFIED: i8 = 1;

/// A thread to unpark. Each thread that ever parks keeps one event.
#[derive(Clone)]
pub(crate) struct Thread(Arc<Parker>);

struct Parker {
    /// Auto-reset, and set only for a parked thread: other wakes make no
    /// system call.
    event: OwnedHandle,
    state: AtomicI8,
}

thread_local! {
    static CURRENT: Thread = {
        // SAFETY: an unnamed event without security attributes.
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        assert!(!event.is_null(), "rt: CreateEventW: {}", std::io::Error::last_os_error());
        // SAFETY: a fresh handle, owned from here on.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        Thread(Arc::new(Parker { event, state: AtomicI8::new(EMPTY) }))
    };
    /// What this thread's next park also waits for, and whom that wakes.
    static WATCH: RefCell<Option<(RawHandle, Waker)>> = const { RefCell::new(None) };
}

pub(crate) fn current() -> Thread {
    CURRENT.with(Clone::clone)
}

impl Thread {
    /// Let the thread's current or next [`park`] return.
    pub(crate) fn unpark(&self) {
        if self.0.state.swap(NOTIFIED, Ordering::Release) == PARKED {
            // SAFETY: a live event.
            unsafe { SetEvent(self.0.event.as_raw_handle()) };
        }
    }
}

/// Block until unparked or the watched object is signaled; may also return
/// for nothing (an event set for a park that the object ended).
pub(crate) fn park() {
    let Thread(me) = current();
    // From `NOTIFIED` to `EMPTY`, or from `EMPTY` to `PARKED`.
    if me.state.fetch_sub(1, Ordering::Acquire) == NOTIFIED {
        return;
    }
    let object = WATCH.with_borrow(|w| w.as_ref().map(|w| w.0));
    let handles = [me.event.as_raw_handle(), object.unwrap_or_default()];
    // SAFETY: as many handles as are counted: a live event of ours, and the
    // object that `poll_signaled` was promised to stay open.
    let first = unsafe {
        let n = 1 + u32::from(object.is_some());
        WaitForMultipleObjects(n, handles.as_ptr(), 0, INFINITE)
    };
    me.state.swap(EMPTY, Ordering::Acquire);
    // (Or the wait failed for the object's sake: whoever watches it finds out.)
    if first != WAIT_OBJECT_0
        && let Some((_, waker)) = WATCH.take()
    {
        waker.wake();
    }
}

/// `Ready` while `object` is signaled (or cannot be waited for: using it
/// tells why). Otherwise this thread, when it next parks in [`crate::run`],
/// also waits for `object`, and wakes `cx` once it is signaled.
///
/// Only for what `run` polls itself, not for a task: the thread that polls a
/// task goes on to other tasks and does not park. One object per thread.
pub fn poll_signaled(object: BorrowedHandle<'static>, cx: &Context<'_>) -> Poll<()> {
    #[cfg(feature = "sim")]
    crate::sim::forbid_blocking("rt::windows::poll_signaled");
    debug_assert!(!crate::task::in_turn(), "rt: a task cannot watch an object");
    let object = object.as_raw_handle();
    // SAFETY: a handle that stays open; does not wait.
    if unsafe { WaitForSingleObject(object, 0) } != WAIT_TIMEOUT {
        return Poll::Ready(());
    }
    let before = WATCH.replace(Some((object, cx.waker().clone())));
    debug_assert!(
        before.is_none_or(|b| b.0 == object),
        "rt: one object per thread"
    );
    Poll::Pending
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::future::{pending, poll_fn};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::{run, spawn, timeout};

    const LONG: Duration = Duration::from_secs(20);

    /// An event that stays set, as a console's input is while there is some.
    fn object() -> BorrowedHandle<'static> {
        // SAFETY: as for `CURRENT`.
        let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
        assert!(!raw.is_null(), "event");
        // SAFETY: a fresh handle, never closed.
        unsafe { BorrowedHandle::borrow_raw(raw) }
    }

    fn signal(object: BorrowedHandle<'_>) {
        // SAFETY: a live event.
        assert_ne!(unsafe { SetEvent(object.as_raw_handle()) }, 0, "set");
    }

    fn unsignal(object: BorrowedHandle<'_>) {
        // SAFETY: a live event.
        let ok =
            unsafe { windows_sys::Win32::System::Threading::ResetEvent(object.as_raw_handle()) };
        assert_ne!(ok, 0, "reset");
    }

    #[test]
    fn an_unpark_before_the_park_is_kept() {
        for _ in 0..3 {
            current().unpark();
            current().unpark();
            park();
        }
        assert_eq!(
            current().0.state.load(Ordering::Relaxed),
            EMPTY,
            "two are one"
        );
    }

    /// Wakes and signals of the object against each other, at every distance
    /// to the wait that chance gives: each is seen, whichever ends the wait.
    #[test]
    fn wakes_and_signals_are_both_seen() {
        let object = object();
        let (tx, rx) = mpsc::channel::<Waker>();
        let woke = Arc::new(AtomicI8::new(0));
        let set = Arc::clone(&woke);
        let other = std::thread::spawn(move || {
            for (i, waker) in rx.iter().enumerate() {
                for _ in 0..i % 97 {
                    std::hint::spin_loop();
                }
                if i % 2 == 0 {
                    signal(object);
                }
                set.store(1, Ordering::Release);
                waker.wake();
                if i % 2 == 1 {
                    signal(object);
                }
            }
        });
        for _ in 0..20_000 {
            let (mut key, mut told) = (false, false);
            let mut asked = false;
            run(timeout(
                LONG,
                poll_fn(|cx| {
                    if !key && poll_signaled(object, cx).is_ready() {
                        unsignal(object);
                        key = true;
                    }
                    if !asked {
                        asked = true;
                        tx.send(cx.waker().clone()).expect("other thread");
                    }
                    told |= woke.swap(0, Ordering::Acquire) == 1;
                    if key && told {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            ))
            .expect("a wake or a signal was lost");
        }
        drop(tx);
        other.join().expect("other thread");
    }

    /// A future that never lets its thread park still sees the object.
    #[test]
    fn a_flood_of_wakes_does_not_hide_the_object() {
        let object = object();
        let mut polls = 0;
        run(poll_fn(|cx| {
            polls += 1;
            if polls == 100 {
                signal(object);
            }
            cx.waker().wake_by_ref();
            assert!(polls <= 100, "not seen");
            poll_signaled(object, cx)
        }));
    }

    /// The object is seen while a task blocks its worker in a `run` of its
    /// own, and does not end that one.
    #[test]
    fn seen_while_a_task_blocks() {
        let object = object();
        let (tx, rx) = crate::sync::oneshot::channel::<()>();
        let (blocked, is_blocked) = mpsc::channel();
        let task = spawn(async move {
            run(async {
                blocked.send(()).expect("test");
                rx.await.expect("sender");
            });
        });
        is_blocked.recv().expect("task");
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            signal(object);
        });
        run(timeout(LONG, poll_fn(|cx| poll_signaled(object, cx)))).expect("seen");
        assert!(!task.is_finished(), "still blocked");
        tx.complete(()).expect("task");
        run(timeout(LONG, task)).expect("the task goes on");
        other.join().expect("other thread");
    }

    /// What cannot be waited for is ready at once, not waited for or spun on.
    #[test]
    fn a_dead_object_is_ready() {
        // SAFETY: no handle has this value; it is only waited for.
        let dead = unsafe { BorrowedHandle::borrow_raw(0x7fff_0000 as RawHandle) };
        run(poll_fn(|cx| poll_signaled(dead, cx)));
        // And one that dies during the wait ends it.
        WATCH.set(Some((dead.as_raw_handle(), Waker::noop().clone())));
        park();
        assert!(WATCH.take().is_none(), "told");
    }

    #[test]
    #[should_panic(expected = "a task cannot watch")]
    #[cfg(debug_assertions)]
    fn not_for_a_task() {
        let object = object();
        run(spawn(async move {
            poll_fn(|cx| poll_signaled(object, cx)).await;
            pending::<()>().await;
        }));
    }
}
