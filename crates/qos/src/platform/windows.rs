//! Windows: thread priority + power throttling (EcoQoS / HighQoS) + background mode.
//!
//! | Qos | Priority | Power throttling |
//! |-----|----------|------------------|
//! | `UserInteractive` | `HIGHEST` | HighQoS (never throttle) |
//! | `UserInitiated` | `ABOVE_NORMAL` | HighQoS |
//! | `Default` | `NORMAL` | OS decides |
//! | `Utility` | `BELOW_NORMAL` | EcoQoS |
//! | `Background` | background mode (CPU + I/O + memory priority) | EcoQoS |

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_THREAD_MODE_ALREADY_BACKGROUND,
    ERROR_THREAD_MODE_NOT_BACKGROUND, HANDLE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    THREAD_MODE_BACKGROUND_END, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_NORMAL, ThreadPowerThrottling,
};

use crate::Qos;

/// Set once if the OS predates thread power throttling (pre-1709).
static NO_THROTTLING: AtomicBool = AtomicBool::new(false);

/// Calling-thread pseudo-handle (no close needed).
#[inline]
fn this_thread() -> HANDLE {
    // SAFETY: no preconditions.
    unsafe { GetCurrentThread() }
}

fn set_priority(priority: THREAD_PRIORITY, benign: u32) -> io::Result<()> {
    // SAFETY: valid thread pseudo-handle; plain integer argument.
    if unsafe { SetThreadPriority(this_thread(), priority) } != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(benign as i32) {
        Ok(())
    } else {
        Err(err)
    }
}

fn set_throttling(qos: Qos) {
    if NO_THROTTLING.load(Ordering::Relaxed) {
        return;
    }
    let (control, state) = match qos {
        Qos::Default => (0, 0),
        Qos::Utility | Qos::Background => (
            THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        ),
        Qos::UserInitiated | Qos::UserInteractive => (THREAD_POWER_THROTTLING_EXECUTION_SPEED, 0),
    };
    let info = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: state,
    };
    // SAFETY: calling-thread pseudo-handle; `info` matches the class's layout and size.
    let ok = unsafe {
        SetThreadInformation(
            this_thread(),
            ThreadPowerThrottling,
            (&raw const info).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        )
    };
    // Throttling is a hint: only remember "unsupported" so we stop retrying.
    if ok == 0 && io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
    {
        NO_THROTTLING.store(true, Ordering::Relaxed);
    }
}

pub fn apply(prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    set_throttling(qos);
    if qos == Qos::Background {
        return set_priority(
            THREAD_MODE_BACKGROUND_BEGIN,
            ERROR_THREAD_MODE_ALREADY_BACKGROUND,
        );
    }
    // Leave background mode only if we might be in it (unknown or Background).
    if matches!(prev, None | Some(Qos::Background)) {
        set_priority(THREAD_MODE_BACKGROUND_END, ERROR_THREAD_MODE_NOT_BACKGROUND)?;
    }
    let priority = match qos {
        Qos::UserInteractive => THREAD_PRIORITY_HIGHEST,
        Qos::UserInitiated => THREAD_PRIORITY_ABOVE_NORMAL,
        Qos::Utility => THREAD_PRIORITY_BELOW_NORMAL,
        Qos::Default | Qos::Background => THREAD_PRIORITY_NORMAL,
    };
    set_priority(priority, 0)
}
