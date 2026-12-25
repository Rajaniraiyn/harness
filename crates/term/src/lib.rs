//! Terminal and console OS layer: raw mode, signals, size, reads and writes.
//!
//! * [`open`]: an [`os::Terminal`] on a Unix tty (termios) or a Windows console,
//!   with a non-interactive fallback when stdin/stdout are not terminals.
//! * [`RealFs`]: [`os::Fs`] on the real filesystem via `rt::spawn_blocking`.
//! * [`env()`]: the [`os::Env`] the app starts with.
//!
//! One raw session per process (a lease; a second gets
//! [`ErrorKind::ResourceBusy`](std::io::ErrorKind)). Whatever way the process ends while raw —
//! [`leave_raw`](os::Terminal::leave_raw), drop, panic (also under `panic = "abort"`), a
//! fatal signal, a console close — the cooked modes come back and
//! [`Modes::restore`](os::Modes) is written.

mod env;
mod fs;
mod lease;
mod piped;
#[cfg_attr(
    all(not(windows), not(test)),
    expect(
        dead_code,
        reason = "the Windows probe is pure and tested on every host"
    )
)]
mod probe;
#[cfg(unix)]
mod unix;
#[cfg(any(test, kani))]
mod verify;
#[cfg(windows)]
mod windows;

pub use env::env;
pub use fs::RealFs;

#[cfg(unix)]
pub use unix::open;
#[cfg(windows)]
pub use windows::open;

/// Said when a release build panics.
#[cfg(any(unix, windows))]
const PANICKED: &[u8] = b"harness stopped: it ran into a bug of its own. \
Please report it, with what you were doing.\n";

/// A panic of a release build (`panic=immediate-abort`).
#[cfg(test)]
fn trap() -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: ends the process.
    unsafe {
        std::arch::asm!("ud2", options(noreturn))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: ends the process.
    unsafe {
        std::arch::asm!("brk #1", options(noreturn))
    }
}
