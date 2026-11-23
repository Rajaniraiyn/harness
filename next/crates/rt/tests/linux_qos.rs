//! Linux / Android: each `Qos` class sets the knobs of the `rt::qos` table on the calling
//! thread (scheduler policy, nice value, timer slack), read back from `/proc`. Each class
//! runs on a fresh thread: all of them only lower or keep the priority, so they need no
//! privilege.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{fs, thread};

use rt::Qos;

const SCHED_OTHER: u32 = 0;
const SCHED_IDLE: u32 = 5;

/// The calling thread's scheduler policy, nice value and timer slack.
#[derive(Debug, PartialEq, Eq)]
struct Knobs {
    policy: u32,
    nice: i32,
    slack_ns: u64,
}

fn knobs() -> Knobs {
    let stat = fs::read_to_string("/proc/thread-self/stat").expect("stat");
    // Fields 3 onwards, after the `(comm)` that may itself hold spaces.
    let fields: Vec<&str> = stat[stat.rfind(')').expect("comm") + 2..]
        .split(' ')
        .collect();
    Knobs {
        nice: fields[19 - 3].parse().expect("nice"),
        policy: fields[41 - 3].parse().expect("policy"),
        slack_ns: rustix::thread::current_timer_slack().expect("prctl(PR_GET_TIMERSLACK)"),
    }
}

fn on_fresh_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    thread::spawn(f).join().expect("thread")
}

fn applied(qos: Qos) -> Knobs {
    on_fresh_thread(move || {
        rt::qos::set_current(qos).expect("the class applies");
        assert_eq!(
            rt::qos::current(),
            qos,
            "current() reports the applied class"
        );
        knobs()
    })
}

#[test]
fn each_class_sets_its_row_of_the_table() {
    let row = |policy, nice, slack_ns| Knobs {
        policy,
        nice,
        slack_ns,
    };
    assert_eq!(applied(Qos::Default), row(SCHED_OTHER, 0, 50_000));
    assert_eq!(applied(Qos::Utility), row(SCHED_OTHER, 10, 50_000));
    assert_eq!(applied(Qos::UserInitiated), row(SCHED_OTHER, 0, 1_000));
    assert_eq!(applied(Qos::Interactive), row(SCHED_OTHER, 0, 1_000));
    let background = applied(Qos::Background);
    assert_eq!(background.policy, SCHED_IDLE, "SCHED_IDLE");
    assert_eq!(background.slack_ns, 10_000_000, "wide slack");
}

/// A job runs at its own class on its own thread, and the caller's class is untouched.
#[test]
fn work_applies_its_class_on_the_job_thread() {
    rt::block_on(async {
        let idle = rt::work(Qos::Background, knobs).expect("submit").await;
        assert_eq!(idle.policy, SCHED_IDLE);
        let utility = rt::work(Qos::Utility, knobs).expect("submit").await;
        assert_eq!(utility.nice, 10);
        assert_eq!(utility.policy, SCHED_OTHER);
        let caller = knobs();
        assert_eq!(caller.policy, SCHED_OTHER, "the caller keeps its class");
        assert_eq!(rt::qos::current(), Qos::Default);
    });
}

/// A job at the caller's own class sets nothing: it inherits the caller's knobs.
#[test]
fn work_inherits_the_callers_class() {
    on_fresh_thread(|| {
        rt::qos::set_current(Qos::Utility).expect("utility");
        rt::block_on(async {
            let inherited = rt::work(Qos::Utility, knobs).expect("submit").await;
            assert_eq!(inherited.nice, 10);
        });
    });
}
