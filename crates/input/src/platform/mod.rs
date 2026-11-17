//! OS backends — raw TTY mode + small binding policy hooks.

#[cfg(unix)]
mod unix;
#[cfg(not(any(unix, windows)))]
mod unsupported;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::RawMode;
#[cfg(not(any(unix, windows)))]
pub(crate) use unsupported::RawMode;
#[cfg(windows)]
pub(crate) use windows::RawMode;

/// macOS chat/form idiom: Cmd+Enter submits.
#[inline]
pub(crate) fn super_enter_accepts() -> bool {
    cfg!(target_os = "macos")
}

/// Windows: Ctrl+Up/Down → buffer ends. Else → history (when the host forwards them).
#[inline]
pub(crate) fn ctrl_vertical_is_history() -> bool {
    !cfg!(windows)
}
