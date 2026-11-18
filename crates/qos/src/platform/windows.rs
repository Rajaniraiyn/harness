//! Windows: thread priority + power throttling (`EcoQoS` / `HighQoS`) + background mode.
//!
//! The per-class table is [`knobs`]; [`set_process`] applies the same policy
//! process-wide.

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_THREAD_MODE_ALREADY_BACKGROUND,
    ERROR_THREAD_MODE_NOT_BACKGROUND, HANDLE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    SetThreadInformation, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    THREAD_MODE_BACKGROUND_END, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_NORMAL, ThreadPowerThrottling,
};

use crate::Qos;

/// Set once if the OS predates thread power throttling (pre-1709).
static NO_THROTTLING: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Whether the last power hint actually enabled HighQoS.
    static HIGH_QOS_SET: Cell<bool> = const { Cell::new(false) };
}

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

/// Every priority / low-power knob for one class.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    /// Thread priority; `None` = background mode (lowers CPU, I/O and memory
    /// priority together; left via `THREAD_MODE_BACKGROUND_END`).
    priority: Option<THREAD_PRIORITY>,
    /// Execution-speed throttling: `Some(true)` = `EcoQoS`, `Some(false)` =
    /// `HighQoS` (never throttle), `None` = the OS decides.
    eco: Option<bool>,
}

const fn knobs(qos: Qos) -> Knobs {
    let (priority, eco) = match qos {
        Qos::Background => (None, Some(true)),
        Qos::Utility => (Some(THREAD_PRIORITY_BELOW_NORMAL), Some(true)),
        Qos::Default => (Some(THREAD_PRIORITY_NORMAL), None),
        Qos::UserInitiated => (Some(THREAD_PRIORITY_ABOVE_NORMAL), Some(false)),
        Qos::UserInteractive => (Some(THREAD_PRIORITY_HIGHEST), Some(false)),
    };
    Knobs { priority, eco }
}

/// `(ControlMask, StateMask)` for `flags` under `eco`.
const fn masks(eco: Option<bool>, flags: u32) -> (u32, u32) {
    match eco {
        None => (0, 0),
        Some(true) => (flags, flags),
        Some(false) => (flags, 0),
    }
}

fn set_throttling(eco: Option<bool>) -> bool {
    if NO_THROTTLING.load(Ordering::Relaxed) {
        return false;
    }
    let (control, state) = masks(eco, THREAD_POWER_THROTTLING_EXECUTION_SPEED);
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
    ok != 0
}

#[cold]
pub(crate) fn apply(prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    let Knobs { priority, eco } = knobs(qos);
    // The two high classes differ only in thread priority. Reuse the hint
    // only after success so a transient failure is retried on the next switch.
    if eco == Some(false) {
        if !matches!(prev, Some(Qos::UserInitiated | Qos::UserInteractive)) || !HIGH_QOS_SET.get() {
            HIGH_QOS_SET.set(set_throttling(eco));
        }
    } else {
        set_throttling(eco);
    }
    let Some(priority) = priority else {
        return set_priority(
            THREAD_MODE_BACKGROUND_BEGIN,
            ERROR_THREAD_MODE_ALREADY_BACKGROUND,
        );
    };
    // Leave background mode only if we might be in it (unknown or Background).
    if matches!(prev, None | Some(Qos::Background)) {
        set_priority(THREAD_MODE_BACKGROUND_END, ERROR_THREAD_MODE_NOT_BACKGROUND)?;
    }
    set_priority(priority, 0)
}

/// Process-wide power policy from the same table: `Utility` / `Background`
/// opt every thread into `EcoQoS` and ignore timer-resolution requests (so no
/// library can force 1 ms ticks); `UserInitiated` / `UserInteractive` opt out of
/// both; `Default` hands both back to the OS. Per-thread [`crate::set_current`]
/// still wins for execution speed.
///
/// # Errors
/// `SetProcessInformation` failed (e.g. before Windows 10 1709).
pub fn set_process(qos: Qos) -> io::Result<()> {
    let eco = knobs(qos).eco;
    // IGNORE_TIMER_RESOLUTION needs Windows 11; retry without it on older systems.
    let full =
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    set_process_masks(masks(eco, full)).or_else(|e| {
        if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            set_process_masks(masks(eco, PROCESS_POWER_THROTTLING_EXECUTION_SPEED))
        } else {
            Err(e)
        }
    })
}

fn set_process_masks((control, state): (u32, u32)) -> io::Result<()> {
    let info = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: state,
    };
    // SAFETY: no preconditions; returns a pseudo-handle.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `info` matches ProcessPowerThrottling's layout and size.
    let ok = unsafe {
        SetProcessInformation(
            process,
            ProcessPowerThrottling,
            (&raw const info).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
