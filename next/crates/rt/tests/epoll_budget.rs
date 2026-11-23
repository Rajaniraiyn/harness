//! Linux / Android: `Driver::dispatch(budget)` runs at most `budget` callbacks, leaves the
//! rest ready (the fd stays readable), and a return below the budget proves the set was
//! drained. An edge-triggered host loops on exactly that.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    io::Write,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use rustix::event::{PollFd, PollFlags};

fn readable(driver: &rt::epoll::Driver) -> bool {
    let fd = driver.fd();
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    rustix::event::poll(
        &mut fds,
        Some(&rustix::time::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    )
    .expect("poll")
        > 0
}

#[test]
fn dispatch_honors_the_budget_and_reports_a_drained_set() {
    const WAITS: u32 = 150;
    let driver = rt::epoll::claim().expect("the first claim drives the set");
    let ran = Arc::new(AtomicU32::new(0));
    let mut waits = Vec::new();
    let mut writers = Vec::new();
    for _ in 0..WAITS {
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let counted = Arc::clone(&ran);
        let wait = rt::Wait::new(reader, rt::Interest::Read, rt::Qos::Default, move || {
            counted.fetch_add(1, Ordering::SeqCst);
        })
        .expect("wait");
        wait.arm().expect("arm");
        writer.write_all(b"x").expect("write");
        waits.push(wait);
        writers.push(writer);
    }

    let budget = NonZeroU32::new(40).expect("nonzero");
    let mut calls = Vec::new();
    while readable(driver) {
        calls.push(driver.dispatch(budget));
    }
    assert_eq!(calls, [40, 40, 40, 30], "full budgets, then a short one");
    assert_eq!(ran.load(Ordering::SeqCst), WAITS, "every wait fired once");
    assert_eq!(driver.dispatch(budget), 0, "nothing left");

    // A budget of one never runs two callbacks, across the internal batch size too.
    let one = NonZeroU32::MIN;
    for wait in &waits {
        wait.arm().expect("re-arm");
    }
    ran.store(0, Ordering::SeqCst);
    assert_eq!(driver.dispatch(one), 1);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(readable(driver), "the rest stays ready");

    // Phase 3: a callback that readies another registration after the batch was fetched. A
    // short return would claim the set drained while the second callback is still due.
    drop(waits);
    drop(writers);
    let (first_reader, mut first_writer) = std::io::pipe().expect("pipe");
    let (second_reader, second_writer) = std::io::pipe().expect("pipe");
    let second_ran = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&second_ran);
    let first = rt::Wait::new(
        first_reader,
        rt::Interest::Read,
        rt::Qos::Default,
        move || {
            (&second_writer)
                .write_all(b"x")
                .expect("ready the second pipe");
        },
    )
    .expect("wait");
    let second = rt::Wait::new(
        second_reader,
        rt::Interest::Read,
        rt::Qos::Default,
        move || {
            counted.fetch_add(1, Ordering::SeqCst);
        },
    )
    .expect("wait");
    first.arm().expect("arm");
    second.arm().expect("arm");
    first_writer.write_all(b"x").expect("write");
    let two = NonZeroU32::new(2).expect("nonzero");
    assert_eq!(
        driver.dispatch(two),
        2,
        "the chained callback ran in the same call"
    );
    assert_eq!(second_ran.load(Ordering::SeqCst), 1);
    assert!(!readable(driver), "drained");
}
