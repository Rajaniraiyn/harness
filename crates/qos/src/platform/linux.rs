//! Linux / Android: nice + best-effort sched policy.

use std::io;

use crate::Qos;

#[inline]
fn nice_delta(qos: Qos) -> i32 {
    match qos {
        Qos::Background => 10,
        Qos::Utility => 5,
        Qos::Default => 0,
        Qos::UserInitiated => -5,
        Qos::UserInteractive => -10,
    }
}

#[inline]
pub fn apply(qos: Qos) -> io::Result<()> {
    let delta = nice_delta(qos);
    // SAFETY: nice(2) adjusts calling thread's nice value (best-effort).
    let _ = unsafe { libc::nice(delta) };

    // SCHED_BATCH for background, SCHED_OTHER otherwise (best-effort).
    #[cfg(target_os = "linux")]
    {
        let policy = match qos {
            Qos::Background => libc::SCHED_BATCH,
            _ => libc::SCHED_OTHER,
        };
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: sched_setscheduler on current thread (pid 0).
        let rc = unsafe { libc::sched_setscheduler(0, policy, &param) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EPERM) {
                return Err(err);
            }
        }
    }

    Ok(())
}
