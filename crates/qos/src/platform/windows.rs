//! Windows: thread priority + power throttling.

use std::io;
use std::mem::size_of;

use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, SetThreadPriority,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL,
    THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_IDLE, THREAD_PRIORITY_NORMAL, ThreadPowerThrottling,
};

use crate::Qos;

#[inline]
pub fn to_priority(qos: Qos) -> i32 {
    match qos {
        Qos::Background => THREAD_PRIORITY_IDLE,
        Qos::Utility => THREAD_PRIORITY_BELOW_NORMAL,
        Qos::Default => THREAD_PRIORITY_NORMAL,
        Qos::UserInitiated => THREAD_PRIORITY_ABOVE_NORMAL,
        Qos::UserInteractive => THREAD_PRIORITY_HIGHEST,
    }
}

#[inline]
pub fn apply(qos: Qos) -> io::Result<()> {
    let throttle = match qos {
        Qos::Background | Qos::Utility => THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        _ => 0,
    };
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: throttle,
    };
    // SAFETY: current-thread handles; structs match Win32 layout.
    unsafe {
        let thread = GetCurrentThread();
        let power = if SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        ) == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        let prio = if SetThreadPriority(thread, to_priority(qos)) == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        power.and(prio)
    }
}
