//! Linux / Android: an embedder claims the epoll set and drives it from its own loop
//! (here a plain `poll(2)` on the driver fd), and one `Ready` on stdin wakes through it.
//!
//! Run with data arriving on stdin, e.g. `(sleep 0.2; echo hi) | epoll_embedder`; the
//! walking-skeleton script in the Linux sandbox does exactly that.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    io::BufRead,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Wake, Waker},
};

struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
#[ignore = "needs a line on stdin: `(sleep 0.2; echo hi) | epoll_embedder --ignored`"]
fn embedder_drives_ready_on_stdin() {
    let driver = rt::epoll::claim().expect("the first claim drives the set");
    assert!(
        rt::epoll::claim().is_none(),
        "the set is claimed exactly once"
    );

    let mut ready = rt::Ready::new(std::io::stdin(), rt::Interest::Read, rt::Qos::Interactive)
        .expect("a claimed set accepts registrations");
    let flag = Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&flag));
    let mut cx = Context::from_waker(&waker);
    let budget = NonZeroU32::new(64).expect("nonzero");

    // The embedder's loop: poll the future; wait for the driver fd; dispatch.
    while ready
        .poll_ready(&mut cx)
        .map(|r| r.expect("armed"))
        .is_pending()
    {
        let fd = driver.fd();
        let mut fds = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        rustix::event::poll(&mut fds, None).expect("poll");
        driver.dispatch(budget);
        assert!(
            flag.0.swap(false, Ordering::AcqRel),
            "the readiness callback woke the waker"
        );
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).expect("read");
    assert_eq!(line.trim(), "hi");
}
