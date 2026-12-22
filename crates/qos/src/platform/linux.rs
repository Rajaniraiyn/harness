//! Linux: policy, nice and uclamp in one `sched_setattr`, plus timer slack.
//! Android: `setpriority` bands plus timer slack (the framework owns
//! cgroups and policies).
//!
//! `sched_setattr` with the uclamp fields is a raw syscall: neither libc's
//! struct nor rustix covers it. Timer slack and `setpriority` go through
//! rustix.
//!
//! New threads inherit their creator's nice value, policy and timer slack.
//! Raising priority or leaving `SCHED_IDLE` may fail with `EPERM` without
//! `CAP_SYS_NICE` or a permissive `RLIMIT_NICE`.

use std::io;
use std::num::NonZeroU64;
use std::thread::JoinHandle;

use crate::Qos;

/// Every priority / low-power knob for one class.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    /// Absolute nice value (Android: `THREAD_PRIORITY_*` bands). Linux uses
    /// it for `SCHED_OTHER` / `SCHED_BATCH`; `SCHED_IDLE` ignores it.
    nice: i32,
    /// `PR_SET_TIMERSLACK` in ns; 0 restores the thread's inherited default.
    slack_ns: u64,
    /// Scheduler policy: `SCHED_IDLE` runs only on otherwise idle CPUs,
    /// `SCHED_BATCH` skips wakeup preemption.
    #[cfg(target_os = "linux")]
    policy: u32,
    /// uclamp max (0..=1024): caps the frequency schedutil picks (1024 = none).
    #[cfg(target_os = "linux")]
    util_max: u32,
}

/// `SCHED_OTHER` / `SCHED_NORMAL`.
#[cfg(target_os = "linux")]
const SCHED_OTHER: u32 = 0;
/// `SCHED_BATCH`.
#[cfg(target_os = "linux")]
const SCHED_BATCH: u32 = 3;
/// `SCHED_IDLE`.
#[cfg(target_os = "linux")]
const SCHED_IDLE: u32 = 5;

const fn knobs(qos: Qos) -> Knobs {
    #[cfg(target_os = "linux")]
    let (policy, util_max) = match qos {
        Qos::Background => (SCHED_IDLE, 256),
        Qos::Utility => (SCHED_BATCH, 1024),
        Qos::Default | Qos::UserInitiated | Qos::UserInteractive => (SCHED_OTHER, 1024),
    };
    let (nice, slack_ns) = match qos {
        Qos::Background => (19, 10_000_000),
        Qos::Utility => (10, 1_000_000),
        Qos::Default => (0, 0),
        Qos::UserInitiated => (-4, 0),
        Qos::UserInteractive => (-8, 0),
    };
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

    /// `struct sched_attr` up to `SCHED_ATTR_SIZE_VER1` (libc's stops at VER0).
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

    /// `SCHED_FLAG_UTIL_CLAMP_MAX`.
    const UTIL_CLAMP_MAX: u64 = 0x40;
    /// Set once the kernel rejects uclamp (pre-5.3 or `CONFIG_UCLAMP_TASK=n`).
    static NO_UCLAMP: AtomicBool = AtomicBool::new(false);

    fn call(attr: &mut SchedAttr) -> io::Result<()> {
        // SAFETY: pid 0 = calling thread; `attr` is a writable sched_attr of at
        // least `attr.size` bytes (the kernel may write its size back on E2BIG).
        let rc = unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw mut *attr, 0) };
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    let mut attr = SchedAttr {
        size: size_of::<SchedAttr>() as u32,
        policy: k.policy,
        nice: k.nice,
        ..SchedAttr::default()
    };
    if !NO_UCLAMP.load(Ordering::Relaxed) {
        attr.flags = UTIL_CLAMP_MAX;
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
    attr.util_max = 0;
    call(&mut attr)
}

#[cfg(target_os = "android")]
fn set_sched(k: Knobs) -> io::Result<()> {
    // Niceness is per thread: PRIO_PROCESS with a tid sets just this one.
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

/// Block every signal but the faults on this thread; returns the mask before.
/// (Miri has no signals.)
fn block_signals() -> libc::sigset_t {
    // SAFETY: an all-zero sigset is a valid value to initialise.
    let mut all: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut before = all;
    if cfg!(miri) {
        return before;
    }
    // SAFETY: valid out-pointer.
    unsafe { libc::sigfillset(&raw mut all) };
    for own in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
        libc::SIGTRAP,
        libc::SIGSYS,
    ] {
        // SAFETY: valid set pointer.
        unsafe { libc::sigdelset(&raw mut all, own) };
    }
    // SAFETY: valid set pointers.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const all, &raw mut before) };
    before
}

/// Back to the mask [`block_signals`] returned.
fn unblock_signals(before: &libc::sigset_t) {
    if !cfg!(miri) {
        // SAFETY: valid set pointer.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, before, std::ptr::null_mut()) };
    }
}

/// Start a worker thread at `qos`, deaf to signals sent to the process
/// (`kill`, Ctrl+Z, a resize): those are for the main thread, which owns the
/// terminal. Threads it starts itself (libcurl's resolvers) inherit that.
/// Faults and `abort` still raise theirs here (glibc's `abort` would skip a
/// handler for a blocked SIGABRT).
///
/// # Errors
/// The OS refused to start a thread.
pub fn spawn(
    name: &str,
    stack: usize,
    qos: Qos,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    // Blocked here first: a new thread inherits the mask, so it never has an
    // instant without it. What arrives meanwhile is delivered right after.
    let before = block_signals();
    let started = std::thread::Builder::new()
        .name(name.into())
        .stack_size(stack)
        .spawn(move || {
            // Unchanged threads are at `Default` already: no syscall then.
            let _ = crate::set_current(qos);
            run();
        });
    unblock_signals(&before);
    started
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Qos, SCHED_IDLE, knobs};

    #[test]
    fn table_is_monotone() {
        let n: Vec<i32> = Qos::ALL.iter().map(|&q| knobs(q).nice).collect();
        assert!(
            n.windows(2).all(|w| w[0] > w[1]),
            "nice falls as the class rises: {n:?}"
        );
        assert_eq!(
            knobs(Qos::Background).policy,
            SCHED_IDLE,
            "background is SCHED_IDLE"
        );
        assert_eq!(
            knobs(Qos::Default).slack_ns,
            0,
            "Default restores the slack"
        );
    }

    /// The class actually lands in the kernel (read back from /proc).
    #[cfg_attr(miri, ignore)]
    #[test]
    fn utility_sets_batch_and_nice() {
        std::thread::spawn(|| {
            super::apply(None, Qos::Utility).unwrap();
            let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
            let rest = &stat[stat.rfind(')').unwrap() + 2..];
            let f: Vec<&str> = rest.split(' ').collect();
            // Fields after the comm: state is f[0] (field 3); nice is field 19, policy 41.
            assert_eq!(f[19 - 3], "10", "nice");
            assert_eq!(f[41 - 3], "3", "policy SCHED_BATCH");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn workers_do_not_take_the_process_signals() {
        fn blocked() -> [bool; 3] {
            // SAFETY: an all-zero sigset is a valid value to initialise.
            let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
            // SAFETY: query only (null new set).
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut set) };
            [libc::SIGTERM, libc::SIGTSTP, libc::SIGSEGV].map(|s| {
                // SAFETY: valid set pointer.
                let member = unsafe { libc::sigismember(&raw const set, s) };
                member == 1
            })
        }
        let before = blocked();
        let worker = super::spawn("w", 64 << 10, Qos::Default, || {
            assert_eq!(blocked(), [true, true, false]);
        });
        assert_eq!(blocked(), before, "the caller's mask is back");
        worker.unwrap().join().unwrap();
    }
}
