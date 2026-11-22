//! Async child processes: tree-scoped spawn, streamed pipes, kill on drop.
//!
//! A [`Child`] owns its whole process tree. On Windows the child is placed in a
//! job object with `KILL_ON_JOB_CLOSE`, so closing the job kills every descendant.
//! On Unix the child leads its own process group, and [`Child::terminate`] and
//! [`Child::kill`] signal the group.
//!
//! Output arrives as [`Pipe`] streams of [`Bytes`] chunks, read through each OS's
//! own pipe facility. Exit is observed per OS, with no `SIGCHLD` handler and no
//! process-global signal state: a thread-pool wait on the process handle on
//! Windows, a `DISPATCH_SOURCE_TYPE_PROC` source on Apple, and `pidfd_open` in the
//! rt epoll set on Linux.
//!
//! Dropping a [`Child`] kills its tree at once; `Drop` never blocks.
#![expect(
    unused_variables,
    reason = "Phase 0: §C stubs; the work units fill the bodies"
)]

use bytes::Bytes;
use std::{
    ffi::{OsStr, OsString},
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

/// A builder for a child process, spawned with [`Command::spawn`].
///
/// Standard output and error are always piped. Standard input defaults to
/// [`Stdin::Null`].
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Phase 0: U13's spawn reads the fields")
)]
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: Vec<(OsString, OsString)>,
    env_clear: bool,
    stdin: Stdin,
}

impl Command {
    /// Starts a command for `program`, with no arguments and the parent's environment.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            env_clear: false,
            stdin: Stdin::Null,
        }
    }

    /// Appends one argument.
    pub fn arg(&mut self, a: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(a.as_ref().to_os_string());
        self
    }

    /// Appends each argument, in order.
    pub fn args<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&mut self, a: I) -> &mut Self {
        self.args
            .extend(a.into_iter().map(|s| s.as_ref().to_os_string()));
        self
    }

    /// Sets the working directory. Without this call the parent's directory is used.
    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Sets `k` to `v` in the child's environment. A later `env` with the same key wins.
    pub fn env(&mut self, k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) -> &mut Self {
        self.env
            .push((k.as_ref().to_os_string(), v.as_ref().to_os_string()));
        self
    }

    /// Starts the child with an empty environment: only variables set by later
    /// [`Command::env`] calls are visible to it.
    pub fn env_clear(&mut self) -> &mut Self {
        self.env_clear = true;
        self.env.clear();
        self
    }

    /// Sets what the child reads from standard input.
    pub fn stdin(&mut self, input: Stdin) -> &mut Self {
        self.stdin = input;
        self
    }

    /// Spawns the child with its standard output and error piped.
    ///
    /// Synchronous, as in `std` and tokio: about one fork/exec or `CreateProcessW`,
    /// roughly 1 ms. The child is placed in a new process tree before it runs.
    ///
    /// # Errors
    ///
    /// Returns the OS error when the program cannot be found or started, or the child
    /// cannot be placed in its tree.
    ///
    /// # Panics
    ///
    /// Panics until U13 lands; the body is a stub.
    pub fn spawn(&mut self) -> io::Result<Child> {
        todo!(
            "U13: CreateProcessW suspended -> KILL_ON_JOB_CLOSE job -> resume; posix_spawn with a process group; pipes"
        )
    }
}

/// What the child reads from its standard input.
///
/// U13 may add a streamed stdin.
#[derive(Debug)]
#[non_exhaustive]
pub enum Stdin {
    /// The child reads end-of-file at once. This is the default.
    Null,
    /// The child reads these bytes, then end-of-file.
    Bytes(Bytes),
}

/// A running child process and its piped output.
///
/// Dropping a `Child` kills its tree immediately, then reaps the process detached; `Drop`
/// never blocks. On Windows, closing the job kills every process in it
/// (`KILL_ON_JOB_CLOSE`). On Unix the process group gets `SIGKILL`. There is no timer: a
/// `KILL` timer only fires while something drives the OS loop, so a child that ignores
/// `TERM` could outlive the CLI. A grace period is the caller's [`Child::terminate`] plus
/// its own `rt::sleep`.
///
/// The pipes are `Option`s as in `std`: `take()` them to stream output while awaiting
/// [`Child::wait`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Child {
    /// The child's standard output, as chunks in arrival order; `None` once taken.
    pub stdout: Option<Pipe>,
    /// The child's standard error, as chunks in arrival order; `None` once taken.
    pub stderr: Option<Pipe>,
    // Handle or pidfd, and the job or process group.
}

impl Child {
    /// Returns the child's process id.
    ///
    /// # Panics
    ///
    /// Panics until U13 lands; the body is a stub.
    pub fn id(&self) -> u32 {
        todo!("U13: the pid recorded at spawn")
    }

    /// Waits for the child to exit and returns its status.
    ///
    /// The future completes from the OS exit notification (§D.1), and no thread blocks on it.
    /// The exit status is cached, so a cancelled `wait` can be retried and a second `wait`
    /// after exit returns the same status.
    ///
    /// # Panics
    ///
    /// Panics when polled until U13 lands.
    /// # Errors
    ///
    /// The OS error from waiting on or reaping the child.
    #[expect(
        clippy::manual_async_fn,
        clippy::unused_self,
        reason = "the signature promises Send; Phase 0 stub body (U13)"
    )]
    pub fn wait(
        &mut self,
    ) -> impl Future<Output = io::Result<std::process::ExitStatus>> + Send + '_ {
        async move { todo!("U13: pidfd / process handle / dispatch proc source, then reap") }
    }

    /// Kills the whole process tree now, without waiting for it to exit.
    ///
    /// # Errors
    ///
    /// Returns the OS error when the tree cannot be signalled or terminated.
    ///
    /// # Panics
    ///
    /// Panics until U13 lands; the body is a stub.
    pub fn kill(&self) -> io::Result<()> {
        todo!("U13: TerminateJobObject / killpg")
    }

    /// Asks the whole process tree to exit, without waiting for it.
    ///
    /// Unix sends `SIGTERM` to the process group; Windows sends
    /// `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT)` to the child's group. The tree may ignore
    /// the request; follow it with [`Child::kill`] after a grace period of the caller's own
    /// (`rt::sleep`).
    ///
    /// # Errors
    ///
    /// Returns the OS error when the group cannot be signalled.
    ///
    /// # Panics
    ///
    /// Panics until U13 lands; the body is a stub.
    pub fn terminate(&self) -> io::Result<()> {
        todo!("U13: killpg(SIGTERM) / GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT)")
    }

    // U13: Drop. Kills the tree at once (Windows closes the job, KILL_ON_JOB_CLOSE; Unix
    // sends SIGKILL to the process group), then reaps detached. No timer: a KILL timer only
    // fires while something drives the OS loop, so a child ignoring TERM could outlive the
    // CLI. Not implemented yet.
}

/// One of a child's output streams, yielded as byte chunks.
///
/// Items are `Some(Ok(chunk))` per read, `Some(Err(_))` on a read error, and `None`
/// at end of stream.
#[derive(Debug)]
pub struct Pipe {
    // rt::iocp::Io (Windows), rt::Ready<OwnedFd> (Unix), or a dispatch read source (Apple).
    _os: (),
}

impl futures_core::Stream for Pipe {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        todo!("U13: read the pipe's OS source; drain after truncation (§4.6)")
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Stdin};
    use std::{ffi::OsString, path::Path};

    #[test]
    fn builder_keeps_arguments_and_env_in_order() {
        let mut cmd = Command::new("tool");
        cmd.arg("-v")
            .args(["a", "b"])
            .current_dir("/w")
            .env("K", "1");
        assert_eq!(cmd.program.as_os_str(), "tool");
        let args: Vec<&str> = cmd
            .args
            .iter()
            .map(|a| a.to_str().expect("utf-8"))
            .collect();
        assert_eq!(args, ["-v", "a", "b"]);
        assert_eq!(cmd.cwd.as_deref(), Some(Path::new("/w")));
        assert_eq!(cmd.env, [(OsString::from("K"), OsString::from("1"))]);
        assert!(matches!(cmd.stdin, Stdin::Null));
    }

    #[test]
    fn env_clear_drops_earlier_env() {
        let mut cmd = Command::new("tool");
        cmd.env("A", "1").env_clear().env("B", "2");
        assert!(cmd.env_clear);
        assert_eq!(cmd.env, [(OsString::from("B"), OsString::from("2"))]);
    }
}
