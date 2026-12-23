//! The one tool the CLI brings: the system's shell. `bash` (else `sh`) on
//! Unix, `PowerShell` on Windows.
//!
//! A command runs in a session of its own, without a terminal: nothing it
//! asks for on one can hang it, and all it starts can be stopped at once.
//! Two threads serve it (one waits for the process, one reads its output)
//! and wake whoever polls. What the model gets is bounded: the start and
//! the end of the output; if that is not all of it, all of it is in a file.
//!
//! A command that outlasts its timeout loses nothing: it goes on in the
//! background, its output in the file, until it ends (which is
//! [news](Tool::poll_news)) or the [`Shell`], and so the session, does.

#[cfg_attr(unix, path = "shell/unix.rs")]
#[cfg_attr(windows, path = "shell/windows.rs")]
mod group;
mod log;

use std::borrow::Cow;
use std::io::{PipeReader, Read as _};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use std::{fmt, io, thread};

use agent::{Progress, Ready, Running, Tool};
use json::{Decode, Schema};
use llm::ToolResult;

use group::Group;
use log::Log;

/// Seconds the model waits for a command unless it says otherwise.
const TIMEOUT: u64 = 120;
/// Seconds it waits for one that belongs in the background: most that cannot
/// start say so by then.
const START: u64 = 1;
/// Commands in the background at once. One more is stopped by its timeout.
const MOST: usize = 8;
/// Output not shown yet beyond which the command has to wait.
const AHEAD: usize = 64 << 10;
/// Output read at once, on the reading thread's stack.
const PIECE: usize = 16 << 10;
/// How long output may still trickle in once the command is done: whatever
/// it left running may keep the pipe open for good.
const GRACE: Duration = Duration::from_millis(100);
/// The threads read into a buffer and wait; they need no more.
const STACK: usize = 128 << 10;
/// Bytes of a command beyond which it goes through a file: Linux takes 128 KB
/// in one argument, Windows 32,767 characters in all, quotes twice.
const LONG: usize = if cfg!(windows) { 14 << 10 } else { 120 << 10 };
/// Bytes of a command that name it once it ended in the background.
const NAME: usize = 200;

/// What the model passes.
#[derive(Decode, Schema)]
struct Input {
    /// The command to run.
    command: String,
    /// Seconds to wait for it (120 if left out).
    timeout: Option<u64>,
    /// Do not wait for it: servers, watchers.
    background: Option<bool>,
}

/// The system's shell, as a tool.
#[derive(Debug)]
pub(crate) struct Shell {
    program: &'static str,
    spec: llm::Tool,
    /// Where commands run, if not where this process does.
    place: Option<Arc<proto::Open>>,
    /// Where long output goes.
    outputs: Option<PathBuf>,
    background: Arc<Background>,
}

impl Shell {
    /// Output that is too long for the model goes to files in `outputs`.
    pub(crate) fn new(place: Option<Arc<proto::Open>>, outputs: Option<PathBuf>) -> Self {
        let program = if cfg!(windows) {
            if has_pwsh() { "pwsh" } else { "powershell" }
        } else if ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"]
            .iter()
            .any(|p| std::path::Path::new(p).exists())
        {
            "bash"
        } else {
            "sh"
        };
        let spec = llm::Tool {
            name: program.into(),
            description: format!(
                "Run a {program} command and get its output (stdout and stderr) and exit status. \
                 Each call is a new shell in the working directory: `cd` and variables do not \
                 carry over. There is no terminal and no input. Long output is cut in the middle \
                 and kept whole in a file. What outlasts its timeout goes on in the background; \
                 you are told when it ends."
            )
            .into(),
            schema: Input::SCHEMA.into(),
        };
        Self {
            program,
            spec,
            place,
            outputs,
            background: Arc::default(),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "starting processes is what this file is for"
    )]
    fn command(&self, script: &str) -> Command {
        let mut command = Command::new(self.program);
        if let Some(place) = &self.place {
            let env = place.env.iter().map(|v| (&v.name, &v.value));
            command.current_dir(&place.cwd).env_clear().envs(env);
        }
        let file = (script.len() > LONG)
            .then(|| {
                self.outputs
                    .as_deref()
                    .and_then(|dir| log::script(dir, script))
            })
            .flatten();
        if cfg!(windows) {
            let script = file.map_or(Cow::Borrowed(script), |file| {
                let file = file.display().to_string().replace('\'', "''");
                format!(". ([scriptblock]::Create([IO.File]::ReadAllText('{file}')))").into()
            });
            command
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(powershell(&script));
        } else if let Some(file) = file {
            command.arg(file);
        } else {
            command.arg("-c").arg(script);
        }
        // Output is read by a model: no colors, no pagers, no editors.
        command
            .stdin(Stdio::null())
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", "true");
        command
    }
}

/// `script`, saying what a shell elsewhere would.
fn powershell(script: &str) -> String {
    // Its output is in the system's old code page otherwise.
    let before = "try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}";
    // It ends with 1 whatever the last program ended with.
    let after = "if ($?) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE } else { exit 1 }";
    format!("{before}\n{script}\n{after}")
}

/// `PowerShell` 7 is there. (Its file may be a link only the system can
/// follow.)
#[expect(clippy::disallowed_methods, reason = "where programs are")]
fn has_pwsh() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("pwsh.exe").symlink_metadata().is_ok())
    })
}

impl Tool for Shell {
    fn spec(&self) -> &llm::Tool {
        &self.spec
    }

    fn start(&self, input: &str) -> Box<dyn Running + Send> {
        match json::decode::<Input>(input) {
            Ok(input) => {
                let limit = match input.background {
                    Some(true) => START,
                    _ => input.timeout.unwrap_or(TIMEOUT).max(1),
                };
                let name = title(&input.command);
                Box::new(Job {
                    run: Some(Run::start(
                        self.command(&input.command),
                        Log::new(self.outputs.clone()),
                    )),
                    name: name[..name.floor_char_boundary(NAME)].to_owned(),
                    background: Arc::clone(&self.background),
                    limit,
                    timeout: rt::sleep(Duration::from_secs(limit)),
                    late: false,
                    stopped: false,
                    partial: Vec::new(),
                    place: None,
                    result: None,
                })
            }
            Err(e) => Box::new(Ready::new(ToolResult::error(format!("bad input: {e}")))),
        }
    }

    fn title(&self, input: &str) -> String {
        title(&json::decode::<Input>(input).map_or_else(|_| input.to_owned(), |i| i.command))
    }

    fn poll_news(&self, cx: &mut Context<'_>) -> Poll<String> {
        self.background.poll(cx)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.background.close();
    }
}

fn title(command: &str) -> String {
    format!("$ {}", command.trim().replace('\n', " \u{23ce} "))
}

/// The commands nobody waits for any more.
#[derive(Debug, Default)]
struct Background {
    list: Mutex<List>,
    /// Each of them, and each about to be one, has a copy.
    places: Arc<()>,
}

#[derive(Debug, Default)]
struct List {
    left: Vec<Left>,
    /// Whoever waits for news.
    waker: Option<Waker>,
    /// The session is over.
    closed: bool,
}

/// A command in the background. Dropping it stops the command.
#[derive(Debug)]
struct Left {
    run: Run,
    id: u32,
    name: String,
    _place: Arc<()>,
}

impl Background {
    fn lock(&self) -> MutexGuard<'_, List> {
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A place for one more, if there is one.
    fn place(&self) -> Option<Arc<()>> {
        let _list = self.lock();
        (Arc::strong_count(&self.places) <= MOST).then(|| Arc::clone(&self.places))
    }

    fn add(&self, left: Left) {
        let mut list = self.lock();
        if list.closed {
            return;
        }
        list.left.push(left);
        let waker = list.waker.take();
        drop(list);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<String> {
        let mut list = self.lock();
        for i in 0..list.left.len() {
            if let Poll::Ready(exit) = list.left[i].run.poll_end(cx) {
                let left = list.left.remove(i);
                drop(list);
                return Poll::Ready(left.news(&exit));
            }
        }
        list.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Stop them all, and whatever is still to come.
    fn close(&self) {
        let mut list = self.lock();
        list.closed = true;
        let left = std::mem::take(&mut list.left);
        drop(list);
        drop(left);
    }
}

impl Left {
    /// How it ended, for the model.
    fn news(&self, exit: &io::Result<ExitStatus>) -> String {
        let how = match exit {
            Ok(status) => status.to_string(),
            Err(e) => e.to_string(),
        };
        let log = self.run.shared.take_log();
        let place = log.whereabouts();
        let mut last = log.last();
        if last.is_empty() {
            "(no more output)".clone_into(&mut last);
        }
        let (id, name) = (self.id, &self.name);
        format!("Background process {id} ended ({how}{place}): {name}\n{last}")
    }
}

/// What the threads and the poller share.
#[derive(Debug, Default)]
struct State {
    /// Output not reported yet.
    fresh: Vec<u8>,
    /// What it started, while it can be signalled.
    group: Option<Group>,
    /// Nobody watches it: it is in the background.
    unseen: bool,
    /// The output is complete.
    eof: bool,
    /// How it ended.
    exit: Option<io::Result<ExitStatus>>,
    /// Nobody listens any more.
    stopped: bool,
    waker: Option<Waker>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// `fresh` was taken, or nobody will.
    room: Condvar,
    /// All output. (Written to disk under a lock of its own: whoever polls
    /// takes it at the end only.)
    log: Mutex<Log>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_log(&self) -> Log {
        std::mem::take(&mut *self.log())
    }

    /// Change the state and wake the poller.
    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.lock();
        let r = change(&mut state);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        r
    }

    /// Stop everything the command started.
    fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        let group = state.group.take();
        if let Some(group) = &group {
            // (Before the lock is gone, and with it the claim on its id.)
            group.kill();
        }
        drop(state);
        drop(group);
        self.room.notify_all();
    }

    /// Run `command` to its end (on a thread that lives as long as it does).
    fn run(self: &Arc<Self>, mut command: Command) -> io::Result<ExitStatus> {
        let (output, to) = io::pipe()?;
        command.stdout(to.try_clone()?).stderr(to);
        let mut child = self.update(|state| {
            if state.stopped {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let (child, group) = Group::start(&mut command)?;
            state.group = Some(group);
            Ok::<_, io::Error>(child)
        })?;
        // The command holds our copies of the pipe's writing end.
        drop(command);
        let shared = Arc::clone(self);
        let reading = spawn("output", move || shared.read(output));
        if reading.is_err() {
            self.stop();
        }
        let waited = group::wait(&mut child);
        // Not yet reaped, so the id is still this process's: from here on
        // nobody signals it.
        let group = self.lock().group.take();
        if let Some(group) = group {
            group.release();
        }
        waited?;
        let status = child.wait()?;
        reading.map(|()| status)
    }

    fn read(&self, mut output: PipeReader) {
        let mut buffer = [0; PIECE];
        loop {
            let n = match output.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            // What a command left running says later is read, so that it goes
            // on, and dropped.
            if self.lock().stopped {
                continue;
            }
            self.log().push(&buffer[..n]);
            if self.lock().unseen {
                continue;
            }
            self.update(|s| {
                if !s.unseen {
                    s.fresh.extend_from_slice(&buffer[..n]);
                }
            });
            let full = |s: &mut State| s.fresh.len() > AHEAD && !s.stopped && !s.unseen;
            drop(
                self.room
                    .wait_while(self.lock(), full)
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
        self.update(|s| s.eof = true);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a thread that waits for a process, whatever the runtime"
)]
fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let thread = thread::Builder::new().name(name.to_owned());
    thread.stack_size(STACK).spawn(run).map(drop)
}

/// A command under way. Dropping it stops the command.
struct Run {
    shared: Arc<Shared>,
    /// The command is done; its output has until then.
    grace: Option<rt::Sleep>,
}

impl fmt::Debug for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Run").finish_non_exhaustive()
    }
}

impl Run {
    fn start(command: Command, log: Log) -> Self {
        let shared = Arc::new(Shared {
            log: Mutex::new(log),
            ..Shared::default()
        });
        let run = Arc::clone(&shared);
        let started = spawn("command", move || {
            let exit = run.run(command);
            run.update(|s| s.exit = Some(exit));
        });
        if let Err(e) = started {
            shared.update(|s| s.exit = Some(Err(e)));
        }
        Self {
            shared,
            grace: None,
        }
    }

    /// Its end, once the output is complete too, and taken.
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<ExitStatus>> {
        let mut state = self.shared.lock();
        if !state.fresh.is_empty() {
            // It came just now, and nobody would say so.
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if state.exit.is_some() {
            let grace = self.grace.get_or_insert_with(|| rt::sleep(GRACE));
            let whole = state.eof || matches!(state.exit, Some(Err(_)));
            if (whole || poll(grace, cx))
                && let Some(exit) = state.exit.take()
            {
                state.stopped = true;
                return Poll::Ready(exit);
            }
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

fn poll(sleep: &mut rt::Sleep, cx: &mut Context<'_>) -> bool {
    std::pin::Pin::new(sleep).poll(cx).is_ready()
}

impl Drop for Run {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// A command the model waits for. Dropping it stops the command.
#[derive(Debug)]
struct Job {
    /// Until it goes to the background.
    run: Option<Run>,
    name: String,
    background: Arc<Background>,
    /// Seconds until it does.
    limit: u64,
    timeout: rt::Sleep,
    late: bool,
    /// It was late, and there was no place for it.
    stopped: bool,
    /// The start of a character cut by a read.
    partial: Vec<u8>,
    /// Its id, and its place in the background: it goes there with the answer
    /// (without one, nobody would know of it).
    place: Option<(u32, Arc<()>)>,
    /// What is left to report once all output is.
    result: Option<ToolResult>,
}

impl Job {
    /// `fresh` as text; a character it ends in the middle of waits for the
    /// rest.
    fn text(&mut self, fresh: Vec<u8>) -> String {
        let mut text = std::mem::take(&mut self.partial);
        if text.is_empty() {
            text = fresh;
        } else {
            text.extend(fresh);
        }
        self.partial = text.split_off(text.len() - log::unfinished(&text));
        String::from_utf8_lossy_owned(text)
    }

    /// The timeout is over: send it to the background, or stop it if that is
    /// full. What to show of it, if it goes on.
    fn outlast(&mut self) -> Option<String> {
        let shared = Arc::clone(&self.run.as_ref()?.shared);
        let mut state = shared.lock();
        // It has yet to start, or it just ended: we are woken for either.
        let group = state.group.as_mut()?;
        let Some(place) = self.background.place() else {
            drop(state);
            self.stopped = true;
            shared.stop();
            return None;
        };
        group.outlast_nobody();
        let id = group.id();
        state.unseen = true;
        let fresh = std::mem::take(&mut state.fresh);
        drop(state);
        shared.room.notify_all();
        let (text, whereabouts) = {
            let mut log = shared.log();
            log.save();
            let place = log.whereabouts();
            (std::mem::take(&mut log.ends).text(""), place)
        };
        let note = format!(
            "[still running after {} s; it goes on in the background as process {id}{whereabouts}; \
             to stop it: {}]",
            self.limit,
            Group::how_to_stop(id)
        );
        self.place = Some((id, place));
        self.result = Some(ToolResult::ok(noted(text, &note)));
        Some(format!("{}\n{note}\n", self.text(fresh)))
    }

    /// How it ended, as the model reads it; and a line for the user if it
    /// did not end well.
    fn finish(&self, log: Log, exit: &io::Result<ExitStatus>) -> (ToolResult, Option<String>) {
        let note = match exit {
            _ if self.stopped => Some(format!(
                "stopped after {} s: {MOST} commands are in the background already",
                self.limit
            )),
            Ok(status) if status.success() => None,
            Ok(status) => Some(status.to_string()),
            Err(e) => Some(format!("could not run it: {e}")),
        };
        let mut text = log.text();
        let Some(note) = note else {
            if text.trim().is_empty() {
                "(no output)".clone_into(&mut text);
            }
            return (ToolResult::ok(text), None);
        };
        let note = format!("[{note}]");
        (ToolResult::error(noted(text, &note)), Some(note))
    }
}

/// `text`, and `note` on a line of its own.
fn noted(mut text: String, note: &str) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(note);
    text
}

impl Running for Job {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        if let Some(result) = self.result.take() {
            if let Some((id, place)) = self.place.take()
                && let Some(run) = self.run.take()
            {
                self.background.add(Left {
                    run,
                    id,
                    name: std::mem::take(&mut self.name),
                    _place: place,
                });
            }
            return Poll::Ready(Progress::Done(result));
        }
        self.late = self.late || poll(&mut self.timeout, cx);
        if self.late
            && !self.stopped
            && let Some(shown) = self.outlast()
        {
            return Poll::Ready(Progress::Output(shown));
        }
        let Some(run) = &mut self.run else {
            return Poll::Pending;
        };
        let fresh = std::mem::take(&mut run.shared.lock().fresh);
        if !fresh.is_empty() {
            run.shared.room.notify_all();
            let text = self.text(fresh);
            if !text.is_empty() {
                return Poll::Ready(Progress::Output(text));
            }
        }
        let Some(run) = &mut self.run else {
            return Poll::Pending;
        };
        let exit = std::task::ready!(run.poll_end(cx));
        let log = run.shared.take_log();
        let (result, note) = self.finish(log, &exit);
        match note {
            None => Poll::Ready(Progress::Done(result)),
            Some(note) => {
                self.result = Some(result);
                Poll::Ready(Progress::Output(format!("\n{note}\n")))
            }
        }
    }
}

#[cfg(all(test, unix))]
#[expect(clippy::disallowed_methods, reason = "real processes, files and times")]
mod tests;
