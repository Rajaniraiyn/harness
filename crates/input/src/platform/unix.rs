//! POSIX termios raw mode (stdin).

use std::io;

pub(crate) struct RawMode {
    fd: i32,
    saved: libc::termios,
}

impl RawMode {
    pub(crate) fn enter() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: `STDIN_FILENO` is a live fd; `termios` is a POD the OS fills.
        let mut saved = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: `fd` is stdin; `saved` is a valid `termios` out-param.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        // Drop ISIG so Ctrl+C is a key the editor can clear the line with.
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: apply the modified termios snapshot to stdin.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: restore the termios snapshot taken in `enter`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
        }
    }
}
