//! The Phase 0 primitives under both executors: rt's own `block_on` and the plain
//! thread-park one from testkit (which proves the OS callbacks, not rt, wake the task).
//!
//! On Linux and Android only `rt::block_on` drives the epoll set, so the testkit
//! executor rows run on Windows (and on Apple once U3 lands).

use std::{
    future::{Future, poll_fn},
    time::{Duration, Instant},
};

const SHORT: Duration = Duration::from_millis(30);

async fn sleep_never_early() {
    let start = Instant::now();
    rt::sleep(SHORT).await;
    assert!(
        start.elapsed() >= SHORT,
        "a Sleep must never complete early"
    );
}

#[test]
fn sleep_on_rt_block_on() {
    rt::block_on(sleep_never_early());
}

#[test]
#[cfg(windows)]
fn sleep_on_another_executor() {
    testkit::block_on(sleep_never_early());
}

#[test]
fn sleep_reset_moves_the_deadline() {
    rt::block_on(async {
        let start = Instant::now();
        let mut sleep = std::pin::pin!(rt::sleep(Duration::from_secs(3600)));
        // Arm the far timer, then pull the deadline in.
        assert!(poll_fn(|cx| std::task::Poll::Ready(sleep.as_mut().poll(cx).is_pending())).await);
        sleep.as_mut().reset(start + SHORT);
        sleep.await;
        assert!(start.elapsed() >= SHORT, "reset deadline honored");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the old deadline is gone"
        );
    });
}

#[test]
fn work_returns_and_resumes_panics() {
    rt::block_on(async {
        assert_eq!(
            rt::work(rt::Qos::Background, || 6 * 7)
                .expect("submit")
                .await,
            42
        );
    });
    let panicked = std::panic::catch_unwind(|| {
        rt::block_on(rt::work(rt::Qos::Default, || panic!("job panic")).expect("submit"));
    });
    assert!(panicked.is_err(), "a job's panic resumes on poll");
}

/// A pipe's read end becomes ready when the write end writes.
#[test]
#[cfg(unix)]
fn ready_fires_on_a_pipe() {
    use std::io::{Read, Write};

    let (reader, mut writer) = std::io::pipe().expect("pipe");
    rt::block_on(async move {
        let mut ready =
            rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Interactive).expect("ready");
        let writer = std::thread::spawn(move || {
            std::thread::sleep(SHORT);
            writer.write_all(b"x").expect("write");
            writer
        });
        poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        let mut byte = [0];
        assert_eq!(ready.get().read(&mut byte).expect("read"), 1);
        drop(writer.join().expect("writer"));
    });
}

/// An event handle wakes a task on an executor that is not rt's.
#[test]
#[cfg(windows)]
fn ready_fires_on_an_event() {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

    // SAFETY: plain auto-reset event, no name, no security attributes.
    let raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    assert!(!raw.is_null(), "CreateEventW");
    // SAFETY: `raw` is a fresh handle we own.
    let event = unsafe { OwnedHandle::from_raw_handle(raw) };
    let signal = event.try_clone().expect("duplicate handle");
    let mut ready = rt::Ready::new(event, rt::Interest::Read, rt::Qos::Interactive).expect("ready");
    testkit::block_on(async {
        let setter = std::thread::spawn(move || {
            std::thread::sleep(SHORT);
            // SAFETY: `signal` is a live event handle.
            unsafe { SetEvent(std::os::windows::io::AsRawHandle::as_raw_handle(&signal)) };
            signal
        });
        poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        drop(setter.join().expect("setter"));
    });
}

/// A registration dropped inside its own callback (a waker dropping the last reference to
/// its task does this) neither deadlocks nor frees state under the running callback.
#[test]
fn drop_inside_own_callback() {
    use std::sync::{Arc, Mutex, mpsc};

    let (obj, signal) = signalable();
    let slot = Arc::new(Mutex::new(None));
    let (done, finished) = mpsc::channel();
    let inner = Arc::clone(&slot);
    rt::block_on(async move {
        // Inside the root: on Linux, registrations need the set block_on drives.
        let wait = rt::Wait::new(obj, rt::Interest::Read, rt::Qos::Default, move || {
            let own = inner.lock().expect("slot").take();
            drop(own);
            let _ = done.send(());
        })
        .expect("wait");
        wait.arm().expect("arm");
        *slot.lock().expect("slot") = Some(wait);
        signal();
        let deadline = Instant::now() + Duration::from_secs(10);
        while finished.try_recv().is_err() {
            assert!(Instant::now() < deadline, "the callback never finished");
            rt::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            slot.lock().expect("slot").is_none(),
            "dropped inside its callback"
        );
    });
}

/// Concurrent roots share the driving: one waits on what the other produces.
#[test]
fn dependent_block_on_roots() {
    let (obj, signal) = signalable();
    let waiter = std::thread::spawn(move || {
        rt::block_on(async move {
            let mut ready =
                rt::Ready::new(obj, rt::Interest::Read, rt::Qos::Default).expect("ready");
            poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        });
    });
    rt::block_on(async move {
        rt::sleep(SHORT).await;
        signal();
    });
    waiter.join().expect("the waiting root finished");
}

/// An object that becomes signaled / readable when the returned function runs.
#[cfg(unix)]
fn signalable() -> (std::io::PipeReader, impl FnOnce() + Send + 'static) {
    use std::io::Write;

    let (reader, mut writer) = std::io::pipe().expect("pipe");
    (reader, move || writer.write_all(b"x").expect("write"))
}

#[cfg(windows)]
fn signalable() -> (
    std::os::windows::io::OwnedHandle,
    impl FnOnce() + Send + 'static,
) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

    // SAFETY: a manual-reset event, no name, no security attributes.
    let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    assert!(!raw.is_null(), "CreateEventW");
    // SAFETY: `raw` is a fresh handle we own.
    let event = unsafe { OwnedHandle::from_raw_handle(raw) };
    let setter = event.try_clone().expect("duplicate handle");
    (event, move || {
        // SAFETY: a live event handle.
        unsafe { SetEvent(setter.as_raw_handle()) };
    })
}

/// Concurrent sleeps complete in deadline order, never early (one root polls all three).
#[test]
fn sleeps_complete_in_deadline_order() {
    rt::block_on(async {
        let start = Instant::now();
        let millis = [90, 30, 60];
        let mut sleeps: Vec<_> = millis
            .iter()
            .map(|&ms| Box::pin(rt::sleep_until(start + Duration::from_millis(ms))))
            .collect();
        let mut order = Vec::new();
        poll_fn(|cx| {
            for (n, sleep) in sleeps.iter_mut().enumerate() {
                if !order.contains(&n) && sleep.as_mut().poll(cx).is_ready() {
                    assert!(
                        start.elapsed() >= Duration::from_millis(millis[n]),
                        "sleep {n} completed early"
                    );
                    order.push(n);
                }
            }
            if order.len() == sleeps.len() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        assert_eq!(order, [1, 2, 0], "deadline order");
    });
}

/// A deadline that has already passed completes at the first poll, without an OS timer.
#[test]
fn a_past_deadline_is_ready_at_once() {
    rt::block_on(async {
        let past = Instant::now();
        let mut sleep = std::pin::pin!(rt::sleep_until(past));
        assert!(
            poll_fn(|cx| std::task::Poll::Ready(sleep.as_mut().poll(cx).is_ready())).await,
            "ready on the first poll"
        );
    });
}

/// A `Timer` fires once per `set`, no earlier than its deadline, and `cancel` disarms it.
#[test]
fn timer_fires_once_per_set_and_cancel_disarms() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    rt::block_on(async {
        let fires = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fires);
        let timer = rt::Timer::new(rt::Qos::Default, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("timer");

        timer.set(Instant::now() + SHORT);
        assert_eq!(fires.load(Ordering::SeqCst), 0, "not before the deadline");
        rt::sleep(SHORT * 4).await;
        assert_eq!(fires.load(Ordering::SeqCst), 1, "once per set");

        timer.set(Instant::now() + SHORT * 2);
        timer.cancel();
        rt::sleep(SHORT * 4).await;
        assert_eq!(
            fires.load(Ordering::SeqCst),
            1,
            "a cancelled timer stays quiet"
        );
    });
}
