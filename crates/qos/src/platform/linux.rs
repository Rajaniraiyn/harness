//! [`knobs`] defines scheduler settings per class. Linux sets policy,
//! niceness and the utilization clamp in one `sched_setattr` call.
//! Android sets niceness. Both set timer slack; Android's framework retains
//! control of scheduling groups.
//!
//! `sched_setattr` (with the uclamp fields) is a raw `libc` syscall: neither
//! libc's struct nor rustix covers it. Everything else goes through rustix.
//!
//! New threads inherit their creator's niceness, policy and timer slack.
//! Raising priority or leaving `SCHED_IDLE` may fail with `EPERM` without
//! `CAP_SYS_NICE` or a permissive `RLIMIT_NICE`. Use dedicated threads
//! for work that lowers priority and cannot restore it.

use std::io;
use std::num::NonZeroU64;

use crate::Qos;

/// Every low-power / priority knob for one class.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    /// Absolute nice value (Android: `THREAD_PRIORITY_*` bands). Linux
    /// applies it only to `SCHED_OTHER` / `SCHED_BATCH`: `Background`'s 19 has
    /// no effect there, since `SCHED_IDLE` keeps the nice value it had and
    /// gives the thread the minimum weight whatever that value is.
    nice: i32,
    /// `PR_SET_TIMERSLACK` in ns: lets the kernel coalesce wakeups; 0 restores
    /// the thread's default (the slack it inherited when created).
    slack_ns: u64,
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
        let rc = unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw mut *attr, 0) };
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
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
    // Linux niceness is per thread: PRIO_PROCESS with a tid sets just this one.
    let tid = rustix::thread::gettid();
    Ok(rustix::process::setpriority_process(Some(tid), k.nice)?)
}

pub(crate) fn apply(_prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    let k = knobs(qos);
    set_sched(k)?;
    // Zero (`None`) restores the inherited default slack.
    Ok(rustix::thread::set_current_timer_slack(NonZeroU64::new(
        k.slack_ns,
    ))?)
}
