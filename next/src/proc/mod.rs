//! Async child processes: tree-scoped spawn, streamed pipes, kill on drop.
//!
//! A [`Child`] owns its whole process tree. On Windows the child is placed in a
//! job object with `KILL_ON_JOB_CLOSE`, so closing the job kills every descendant.
//! On Unix the child leads its own process group, and [`Child::terminate`] and
//! [`Child::kill`] signal the group. That is the Unix contract: a descendant that leaves
//! the group (`setsid`, `setpgid`, a daemon's double fork) is outside the tree and
//! outlives the child, as it would under a shell's job control. On Windows the job object
//! holds every descendant, so none escapes.
//!
//! Output arrives as [`Pipe`] streams of [`Bytes`] chunks, read through each OS's
//! own pipe facility. Exit is observed per OS, with no `SIGCHLD` handler and no
//! process-global signal state: a thread-pool wait on the process handle on
//! Windows, a `DISPATCH_SOURCE_TYPE_PROC` source on Apple, and `pidfd_open` in the
//! rt epoll set on Linux.
//!
//! Dropping a [`Child`] kills its tree at once; `Drop` never blocks.

use bytes::Bytes;
use std::{
    ffi::{OsStr, OsString},
    fmt,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitStatus,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

#[cfg(unix)]
#[path = "unix.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;

const CHUNK: usize = 64 * 1024;
const DRAIN: Duration = Duration::from_secs(2);

/// A builder for a child process, spawned with [`Command::spawn`].
///
/// Standard output and error are always piped. Standard input defaults to
/// [`Stdin::Null`].
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    /// Edits on the inherited (or cleared) environment, in call order: `None` removes.
    env: Vec<(OsString, Option<OsString>)>,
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
            .push((k.as_ref().to_os_string(), Some(v.as_ref().to_os_string())));
        self
    }

    /// Removes `k` from the child's environment, inherited or set by an earlier
    /// [`Command::env`]. A later `env` with the same key sets it again.
    pub fn env_remove(&mut self, k: impl AsRef<OsStr>) -> &mut Self {
        self.env.push((k.as_ref().to_os_string(), None));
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
    /// On Linux and Android, returns an error if no rt driver is active. On Apple it returns
    /// [`io::ErrorKind::Unsupported`] before anything is spawned: process-exit registration is
    /// pending the U3 dispatch source.
    pub fn spawn(&mut self) -> io::Result<Child> {
        let exit = Arc::new(Exit::default());
        let (process, stdout, stderr) = os::spawn(self, &exit)?;
        Ok(Child {
            process,
            stdout: Some(Pipe::new(stdout, &exit, 1)),
            stderr: Some(Pipe::new(stderr, &exit, 2)),
            exit,
        })
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command").finish_non_exhaustive()
    }
}

/// What the child reads from its standard input.
#[non_exhaustive]
pub enum Stdin {
    /// The child reads end-of-file at once. This is the default.
    Null,
    /// The child reads these bytes, then end-of-file.
    Bytes(Bytes),
}

impl fmt::Debug for Stdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("Null"),
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(&bytes.len()).finish(),
        }
    }
}

/// A child process and its piped output.
///
/// Dropping the child immediately kills its tree. On Unix, the group leader's
/// status is retained until drop so the group ID stays reserved for the final
/// signal. A leader that is still exiting when the child is dropped is reaped by a job
/// thread, so it does not outlive the rt driver as a zombie.
///
/// Take either pipe to read it concurrently with [`Child::wait`].
#[non_exhaustive]
pub struct Child {
    process: os::Process,
    /// The child's standard output, as chunks in arrival order.
    pub stdout: Option<Pipe>,
    /// The child's standard error, as chunks in arrival order.
    pub stderr: Option<Pipe>,
    exit: Arc<Exit>,
}

impl fmt::Debug for Child {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Child")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

impl Child {
    /// Returns the child's process ID.
    pub fn id(&self) -> u32 {
        self.process.id()
    }

    /// Waits for the child to exit. A cancelled wait can be retried, and later waits
    /// return the cached status.
    ///
    /// # Errors
    ///
    /// Returns the OS error if the exit status cannot be read.
    pub fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send + '_ {
        Waiting(&self.exit)
    }

    /// Kills the whole process tree immediately.
    ///
    /// # Errors
    ///
    /// Returns the OS error when the tree cannot be signalled or terminated.
    pub fn kill(&self) -> io::Result<()> {
        self.process.kill()
    }

    /// Asks the process group to exit via `SIGTERM` on Unix or `CTRL_BREAK_EVENT` on
    /// Windows. Windows requires the child to share the caller's console.
    ///
    /// # Errors
    ///
    /// Returns the OS error when the group cannot be signalled.
    pub fn terminate(&self) -> io::Result<()> {
        self.process.terminate()
    }
}

/// One of a child's output streams.
///
/// Yields nonempty chunks of up to 64 KiB until EOF or a read error. If descendants
/// keep a pipe open, the stream ends two seconds after the reader sees the leader's exit,
/// once nothing is left to read.
pub struct Pipe {
    reader: Option<os::Reader>,
    exit: Arc<Exit>,
    drain: Option<rt::Sleep>,
    slot: usize,
}

impl fmt::Debug for Pipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pipe")
            .field("open", &self.reader.is_some())
            .finish_non_exhaustive()
    }
}

impl Pipe {
    fn new(pipe: os::Reader, exit: &Arc<Exit>, slot: usize) -> Self {
        Self {
            reader: Some(pipe),
            exit: Arc::clone(exit),
            drain: None,
            slot,
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.exit.clear(self.slot);
    }
}

impl futures_core::Stream for Pipe {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let Some(pipe) = &mut this.reader else {
            return Poll::Ready(None);
        };
        if this.drain.is_none() && this.exit.observe(this.slot, cx).is_some() {
            // The bound runs from the reader's first sight of the exit, so a reader that
            // arrives late still gets the whole window for the output already buffered
            // (an OS read can complete asynchronously even when data is waiting).
            this.drain = Some(rt::sleep(DRAIN));
        }
        // Read first: a pipe with output to read is never ended by the bound.
        let result = match pipe.poll_read(cx) {
            Poll::Pending
                if this
                    .drain
                    .as_mut()
                    .is_some_and(|d| Pin::new(d).poll(cx).is_ready()) =>
            {
                Poll::Ready(Ok(None))
            }
            other => other,
        };
        match result {
            Poll::Ready(Ok(Some(bytes))) => Poll::Ready(Some(Ok(bytes))),
            Poll::Ready(end) => {
                this.reader = None;
                this.drain = None;
                this.exit.clear(this.slot);
                Poll::Ready(end.transpose())
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[derive(Debug, Default)]
struct Exit(Mutex<ExitState>);

#[derive(Debug, Default)]
struct ExitState {
    status: Option<(io::Result<ExitStatus>, Instant)>,
    wakers: [Option<Waker>; 3],
}

impl Exit {
    #[cfg(not(target_vendor = "apple"))]
    fn finish(&self, status: io::Result<ExitStatus>) {
        let wakers = {
            let mut state = lock(&self.0);
            state.status = Some((status, Instant::now()));
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }

    fn observe(&self, slot: usize, cx: &Context<'_>) -> Option<(io::Result<ExitStatus>, Instant)> {
        let waker = cx.waker().clone();
        let mut state = lock(&self.0);
        if let Some((status, at)) = &state.status {
            return Some((
                status.as_ref().copied().map_err(|err| {
                    err.raw_os_error()
                        .map_or_else(|| io::Error::from(err.kind()), io::Error::from_raw_os_error)
                }),
                *at,
            ));
        }
        let old = state.wakers[slot].replace(waker);
        drop(state);
        drop(old);
        None
    }

    fn clear(&self, slot: usize) {
        let old = lock(&self.0).wakers[slot].take();
        drop(old);
    }
}

struct Waiting<'a>(&'a Exit);

impl Future for Waiting<'_> {
    type Output = io::Result<ExitStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.0.observe(0, cx) {
            Some((status, _)) => Poll::Ready(status),
            None => Poll::Pending,
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.clear(0);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(not(target_vendor = "apple"))]
fn watch_exit<O: rt::WaitObject>(
    object: O,
    on_signal: impl Fn(&O) + Send + Sync + 'static,
) -> io::Result<()> {
    // Keep the registration through exit, even if Child is already gone. The
    // callback takes it once; rt retires a registration dropped in its callback.
    let slot = Arc::new(Mutex::new(None::<rt::Wait<O>>));
    let signaled = Arc::clone(&slot);
    let wait = rt::Wait::new(object, rt::Interest::Read, rt::Qos::Default, move || {
        let wait = lock(&signaled).take();
        if let Some(wait) = wait {
            on_signal(wait.get());
        }
    })?;
    let mut slot = lock(&slot);
    wait.arm()?;
    *slot = Some(wait);
    Ok(())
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
        assert_eq!(cmd.env, [(OsString::from("K"), Some(OsString::from("1")))]);
        assert!(matches!(cmd.stdin, Stdin::Null));
    }

    #[test]
    fn env_clear_drops_earlier_env() {
        let mut cmd = Command::new("tool");
        cmd.env("A", "1").env_clear().env("B", "2");
        assert!(cmd.env_clear);
        assert_eq!(cmd.env, [(OsString::from("B"), Some(OsString::from("2")))]);
    }

    #[test]
    fn env_remove_is_an_edit_in_order() {
        let mut cmd = Command::new("tool");
        cmd.env("A", "1").env_remove("A");
        assert_eq!(
            cmd.env,
            [("A".into(), Some("1".into())), ("A".into(), None)]
        );
    }
}
