//! `rt::qos` on Linux / Android: scheduler policy, nice value and timer slack of one
//! thread, per the table in [`crate::qos`].
//!
//! New threads inherit all three from their creator, so a class change is only needed
//! where the class differs. Lowering a thread's priority always works; raising it back
//! (leaving `SCHED_IDLE`, a smaller nice value) needs `CAP_SYS_NICE` or a permissive
//! `RLIMIT_NICE` and otherwise fails with `EPERM`: give work that lowers its class a
//! thread of its own (`rt::work` does).

use std::{io, num::NonZeroU64};

use crate::Qos;

/// `SCHED_OTHER` (libc does not export it on Android).
const SCHED_OTHER: libc::c_int = 0;
/// The kernel's default timer slack.
const DEFAULT_SLACK_NS: u64 = 50_000;

/// What one class sets: the policy, the nice value (`SCHED_IDLE` ignores it, so
/// `Background` keeps the thread's own, which stays restorable) and the timer slack.
struct Knobs {
    policy: libc::c_int,
    nice: Option<i32>,
    slack_ns: u64,
}

const fn knobs(qos: Qos) -> Knobs {
    let (policy, nice, slack_ns) = match qos {
        Qos::Background => (libc::SCHED_IDLE, None, 10_000_000),
        Qos::Utility => (SCHED_OTHER, Some(10), DEFAULT_SLACK_NS),
        Qos::Default => (SCHED_OTHER, Some(0), DEFAULT_SLACK_NS),
        Qos::UserInitiated | Qos::Interactive => (SCHED_OTHER, Some(0), 1_000),
    };
    Knobs {
        policy,
        nice,
        slack_ns,
    }
}

/// Applies `qos` to the calling thread (the `rt::qos` table).
pub(crate) fn set_qos(qos: Qos) -> io::Result<()> {
    let knobs = knobs(qos);
    // SAFETY: an all-zero `sched_param` is the valid priority 0 that SCHED_IDLE and
    // SCHED_OTHER require.
    let param: libc::sched_param = unsafe { std::mem::zeroed() };
    // SAFETY: pid 0 is the calling thread; `param` is a valid `sched_param`.
    if unsafe { libc::sched_setscheduler(0, knobs.policy, &raw const param) } == -1 {
        return Err(io::Error::last_os_error());
    }
    if let Some(nice) = knobs.nice {
        // Linux nice values are per thread: PRIO_PROCESS with pid 0 is this thread.
        rustix::process::setpriority_process(None, nice)?;
    }
    Ok(rustix::thread::set_current_timer_slack(NonZeroU64::new(
        knobs.slack_ns,
    ))?)
}
