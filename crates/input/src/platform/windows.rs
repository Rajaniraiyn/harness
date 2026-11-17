//! Windows console raw input mode.

use std::io;

pub(crate) struct RawMode {
    handle: windows_sys::Win32::Foundation::HANDLE,
    saved: u32,
}

impl RawMode {
    pub(crate) fn enter() -> io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
            SetConsoleMode,
        };

        // SAFETY: process stdin handle; borrowed for the process lifetime.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut saved = 0u32;
        // SAFETY: `handle` is a console input handle.
        if unsafe { GetConsoleMode(handle, &mut saved) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut mode = saved;
        // Drop PROCESSED so Ctrl+C reaches the editor instead of raising an event.
        mode &= !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT);
        mode |= ENABLE_VIRTUAL_TERMINAL_INPUT;
        // SAFETY: mode is a valid console flag subset.
        if unsafe { SetConsoleMode(handle, mode) } == 0 {
            mode &= !ENABLE_VIRTUAL_TERMINAL_INPUT;
            if unsafe { SetConsoleMode(handle, mode) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { handle, saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::SetConsoleMode;
        // SAFETY: restore the mode captured in `enter`.
        unsafe {
            let _ = SetConsoleMode(self.handle, self.saved);
        }
    }
}
