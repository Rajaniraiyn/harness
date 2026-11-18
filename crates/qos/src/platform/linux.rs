//! Linux / Android: per-thread scheduler policy, niceness, timer slack and
//! (Linux) utilization clamp, all from one per-class table ([`knobs`]).
//!
//! Linux: one `sched_setattr` sets policy + nice + `uclamp` max atomically.
//! Android: `setpriority(PRIO_PROCESS, tid, band)` plus timer slack. That is
//! narrower than `Process.setThreadPriority`, which also moves the thread
//! between scheduling groups (cgroups / task profiles steering CPU sets,
//! policy and `uclamp`): from native code those stay as the framework set them.
//!
//! New threads inherit the creator's nice value, policy and timer slack, so a
//! thread lowered here passes its class on to every thread it creates.
//!
//! Raising priority (lower nice, leaving `SCHED_IDLE`) needs `CAP_SYS_NICE` or a
//! permissive `RLIMIT_NICE`; otherwise the kernel returns `EPERM`, which is
//! propagated. Lowering is therefore one-way for unprivileged threads — prefer
//! dedicated threads for `Background` / `Utility` work.

use std::io;

use crate::Qos;

/// Every low-power / priority knob for one class.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    /// Absolute nice value (Android: `THREAD_PRIORITY_*` bands).
    nice: i32,
    /// `PR_SET_TIMERSLACK` in ns: lets the kernel coalesce wakeups; 0 restores
    /// the inherited default (50 µs).
    slack_ns: libc::c_ulong,
    /// Linux scheduler policy: `SCHED_IDLE` runs only on otherwise idle CPUs,
    /// `SCHED_BATCH` skips wakeup preemption.
    #[cfg(target_os = "linux")]
    policy: libc::c_int,
    /// Linux `uclamp` max (0..=1024): caps the frequency schedutil picks for
    /// this thread (1024 = unclamped).
    #[cfg(target_os = "linux")]
    util_max: u32,
}

const fn knobs(qos: Qos) -> Knobs {
    /// `SCHED_OTHER` / `SCHED_NORMAL` (not exported by libc on Android).
    const OTHER: libc::c_int = 0;
    let (nice, slack_ns, policy, util_max) = match qos {
        Qos::Background => (19, 10_000_000, libc::SCHED_IDLE, 256),
        Qos::Utility => (10, 1_000_000, libc::SCHED_BATCH, 1024),
        Qos::Default => (0, 0, OTHER, 1024),
        Qos::UserInitiated => (-4, 0, OTHER, 1024),
        Qos::UserInteractive => (-8, 0, OTHER, 1024),
    };
    #[cfg(target_os = "android")]
    let _ = (policy, util_max);
    Knobs {
        nice,
        slack_ns,
        #[cfg(target_os = "linux")]
        policy,
        #[cfg(target_os = "linux")]
        util_max,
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
fn set_sched(k: Knobs) -> io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `sched_attr` up to `SCHED_ATTR_SIZE_VER1` (libc's stops at VER0).
    #[repr(C)]
    #[derive(Default)]
    struct SchedAttr {
        size: u32,
        policy: u32,
        flags: u64,
        nice: i32,
        priority: u32,
        runtime: u64,
        deadline: u64,
        period: u64,
        util_min: u32,
        util_max: u32,
    }

    /// Set once the kernel rejects `uclamp` (pre-5.3 or `CONFIG_UCLAMP_TASK=n`).
    static NO_UCLAMP: AtomicBool = AtomicBool::new(false);

    let call = |attr: &mut SchedAttr| {
        // SAFETY: pid 0 = calling thread; `attr` is a writable sched_attr of
        // `attr.size` bytes. The kernel can write the supported size on E2BIG.
        check(unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw mut *attr, 0) })
    };
    let mut attr = SchedAttr {
        size: size_of::<SchedAttr>() as u32,
        policy: k.policy as u32,
        nice: k.nice,
        ..SchedAttr::default()
    };
    if !NO_UCLAMP.load(Ordering::Relaxed) {
        attr.flags = libc::SCHED_FLAG_UTIL_CLAMP_MAX as u64;
        attr.util_max = k.util_max;
        match call(&mut attr) {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::E2BIG | libc::EINVAL | libc::EOPNOTSUPP)
                ) =>
            {
                NO_UCLAMP.store(true, Ordering::Relaxed);
            }
            res => return res,
        }
    }
    attr.size = std::mem::offset_of!(SchedAttr, util_min) as u32;
    attr.flags = 0;
    call(&mut attr)
}

#[cfg(target_os = "android")]
fn set_sched(k: Knobs) -> io::Result<()> {
    // SAFETY: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    // SAFETY: setpriority on the calling thread's tid (Linux niceness is per-thread).
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, k.nice) };
    check(rc.into())
}

pub(crate) fn apply(_prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    let k = knobs(qos);
    set_sched(k)?;
    // SAFETY: PR_SET_TIMERSLACK on the calling thread; value is a plain integer.
    let rc = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, k.slack_ns) };
    check(rc.into())
}
