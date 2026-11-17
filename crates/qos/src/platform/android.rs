//! Android: `setpriority` mapped to `Process.THREAD_PRIORITY_*` bands.

use std::io;

use crate::Qos;

/// Android `Process.THREAD_PRIORITY_*` style values (also valid `setpriority` niceness).
#[inline]
fn android_priority(qos: Qos) -> i32 {
    match qos {
        Qos::UserInteractive => -8,
        Qos::UserInitiated => -4,
        Qos::Default => 0,
        Qos::Utility => 10,
        Qos::Background => 19,
    }
}

#[inline]
pub fn apply(qos: Qos) -> io::Result<()> {
    let prio = android_priority(qos);
    // SAFETY: setpriority(PRIO_PROCESS, 0, …) on the calling thread's process.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, prio) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        // EACCES/EPERM when raising priority — soft-fail like other backends.
        if err.raw_os_error() == Some(libc::EPERM) || err.raw_os_error() == Some(libc::EACCES) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}
