//! The OS's own way to a hub in another process: a Unix socket only this
//! user can reach, and starting the hub, which is this very program again.
//!
//! Whoever needs a hub and finds none makes the socket, listens on it and
//! hands it to a new process: its own connection waits there from the
//! start, so nothing is polled or tried again. A lock file settles who does
//! that, and lets a hub that leaves be sure that nobody is on their way:
//! connecting holds the lock shared, starting and closing hold it alone.
//!
//! On Windows there is no hub to share yet: [`connect`] says so, and a
//! front end runs one of its own.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{connect, inherit};

use std::path::{Path, PathBuf};

/// Where the sockets are: private to the user, gone after a restart where
/// the OS has such a place.
///
/// | OS | directory |
/// |----|-----------|
/// | macOS | `$TMPDIR/harness` (the per-user temporary directory) |
/// | other Unix | `$XDG_RUNTIME_DIR/harness`, else `run` in the state directory |
#[cfg_attr(windows, expect(unused_variables, reason = "nothing to share yet"))]
pub fn directory(state: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    return None;
    #[cfg(unix)]
    {
        let var = if cfg!(target_vendor = "apple") {
            "TMPDIR"
        } else {
            "XDG_RUNTIME_DIR"
        };
        let runtime = std::env::var_os(var).map(PathBuf::from);
        let runtime = runtime.filter(|p| p.is_absolute());
        runtime
            .map(|p| p.join("harness"))
            .or_else(|| state.map(|p| p.join("run")))
    }
}

/// Connect to the hub.
///
/// # Errors
/// Always: there is none to share.
#[cfg(windows)]
pub fn connect(_: &Path, _: u64, _: &str) -> std::io::Result<Box<dyn os::Conn>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Become the hub.
///
/// # Errors
/// Always: nobody starts one.
#[cfg(windows)]
pub fn inherit() -> std::io::Result<Box<dyn os::Listener>> {
    Err(std::io::ErrorKind::Unsupported.into())
}
