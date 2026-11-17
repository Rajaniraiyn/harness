//! Linux / Android: absolute per-thread niceness, scheduler policy, timer slack.
//!
//! Linux: one `sched_setattr` sets policy + nice atomically —
//! `Background` → `SCHED_IDLE`, `Utility` → `SCHED_BATCH`, others `SCHED_OTHER`.
//! Android: `setpriority(PRIO_PROCESS, tid, band)` like `Process.setThreadPriority`
//! (the framework steers scheduling via cgroups; policies are left alone).
//!
//! Raising priority (lower nice, leaving `SCHED_IDLE`) needs `CAP_SYS_NICE` or a
//! permissive `RLIMIT_NICE`; otherwise the kernel returns `EPERM`, which is
//! propagated. Lowering is therefore one-way for unprivileged threads — prefer
//! dedicated threads for `Background` / `Utility` work.

use std::io;

use crate::Qos;

/// Absolute nice value (Android: `THREAD_PRIORITY_*` bands).
#[inline]
fn nice(qos: Qos) -> i32 {
    match qos {
        Qos::UserInteractive => -8,
        Qos::UserInitiated => -4,
        Qos::Default => 0,
        Qos::Utility => 10,
        Qos::Background => 19,
    }
}

/// Timer slack: coalesce wakeups for low classes; 0 restores the inherited default.
#[inline]
fn timer_slack_ns(qos: Qos) -> libc::c_ulong {
    match qos {
        Qos::Background => 10_000_000,
        Qos::Utility => 1_000_000,
        _ => 0,
    }
}

#[inline]
fn check(rc: libc::c_long) -> io::Result<()> {
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn set_sched(qos: Qos) -> io::Result<()> {
    let policy = match qos {
        Qos::Background => libc::SCHED_IDLE,
        Qos::Utility => libc::SCHED_BATCH,
        _ => libc::SCHED_OTHER,
    };
    // SAFETY: sched_attr is plain-old-data; all-zero is a valid value.
    let mut attr: libc::sched_attr = unsafe { std::mem::zeroed() };
    attr.size = size_of::<libc::sched_attr>() as u32;
    attr.sched_policy = policy as u32;
    attr.sched_nice = nice(qos);
    // SAFETY: pid 0 = calling thread; `attr` is a valid, sized sched_attr.
    check(unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attr, 0) })
}

#[cfg(target_os = "android")]
fn set_sched(qos: Qos) -> io::Result<()> {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    // SAFETY: setpriority on the calling thread's tid (Linux niceness is per-thread).
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice(qos)) };
    check(rc.into())
}

pub fn apply(_prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    set_sched(qos)?;
    // SAFETY: PR_SET_TIMERSLACK on the calling thread; value is a plain integer.
    let rc = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, timer_slack_ns(qos)) };
    check(rc.into())
}
