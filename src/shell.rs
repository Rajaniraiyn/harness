//! The one tool the CLI brings: the system's shell. `bash` (else `sh`) on
//! Unix, `PowerShell` on Windows.
//!
//! A command runs in a session of its own, without a terminal: nothing it
//! asks for on one can hang it, and all it starts can be stopped at once.
//! Two threads serve it (one waits for the process, one reads its output)
//! and wake whoever polls. What the model gets is bounded: the start and
//! the end of the output, and how much is missing in between.

use std::collections::VecDeque;
use std::io::{PipeReader, Read as _};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use std::{fmt, io, thread};

use agent::{Progress, Ready, Running, Tool};
use json::{Decode, Schema};
use llm::ToolResult;

/// Seconds a command may take unless it says otherwise.
const TIMEOUT: u64 = 120;
/// Bytes of output kept from its start, and as many from its end.
const KEEP: usize = 16 << 10;
/// Output not shown yet beyond which the command has to wait.
const AHEAD: usize = 64 << 10;
/// Output read at once, on the reading thread's stack.
const PIECE: usize = 16 << 10;
/// How long output may still trickle in once the command is done: whatever
/// it left running may keep the pipe open for good.
const GRACE: Duration = Duration::from_millis(100);
/// The threads read into a buffer and wait; they need no more.
const STACK: usize = 128 << 10;

/// What the model passes.
#[derive(Decode, Schema)]
struct Input {
    /// The command to run.
    command: String,
    /// Seconds before it is stopped (120 if left out).
    timeout: Option<u64>,
}

/// The system's shell, as a tool.
#[derive(Debug)]
pub(crate) struct Shell {
    program: &'static str,
    spec: llm::Tool,
    place: Option<Place>,
}

/// Where commands run, if not where this process does.
#[derive(Clone)]
pub(crate) struct Place {
    pub(crate) cwd: PathBuf,
    /// All of the environment.
    pub(crate) env: Vec<proto::Var>,
}

/// (Not the environment: there are keys in it.)
impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Place").field(&self.cwd).finish()
    }
}

impl Shell {
    pub(crate) fn new(place: Option<Place>) -> Self {
        let program = if cfg!(windows) {
            "powershell"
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
                 carry over. There is no terminal and no input. Long output is cut in the middle."
            )
            .into(),
            schema: Input::SCHEMA.into(),
        };
        Self {
            program,
            spec,
            place,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "starting processes is what this file is for"
    )]
    fn command(&self, script: &str) -> Command {
        let mut command = Command::new(self.program);
        if cfg!(windows) {
            command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
        } else {
            command.arg("-c");
        }
        if let Some(place) = &self.place {
            let env = place.env.iter().map(|v| (&v.name, &v.value));
            command.current_dir(&place.cwd).env_clear().envs(env);
        }
        // Output is read by a model: no colors, no pagers, no editors.
        command
            .arg(script)
            .stdin(Stdio::null())
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", "true");
        os::detach(&mut command);
        command
    }
}

impl Tool for Shell {
    fn spec(&self) -> &llm::Tool {
        &self.spec
    }

    fn start(&self, input: &str) -> Box<dyn Running + Send> {
        match json::decode::<Input>(input) {
            Ok(input) => {
                let limit = Duration::from_secs(input.timeout.unwrap_or(TIMEOUT).max(1));
                Box::new(Job::start(self.command(&input.command), limit))
            }
            Err(e) => Box::new(Ready::new(ToolResult::error(format!("bad input: {e}")))),
        }
    }

    fn title(&self, input: &str) -> String {
        let command = json::decode::<Input>(input).map_or_else(|_| input.to_owned(), |i| i.command);
        format!("$ {}", command.trim().replace('\n', " \u{23ce} "))
    }
}

/// The start and the end of what went through, and how much did not stay.
#[derive(Debug, Default)]
struct Ends {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    cut: usize,
}

impl Ends {
    fn push(&mut self, bytes: &[u8]) {
        let (head, rest) = bytes.split_at(bytes.len().min(KEEP - self.head.len()));
        self.head.extend_from_slice(head);
        let rest = {
            let skip = rest.len().saturating_sub(KEEP);
            self.cut += skip;
            &rest[skip..]
        };
        let over = (self.tail.len() + rest.len()).saturating_sub(KEEP);
        self.cut += over;
        self.tail.drain(..over);
        self.tail.extend(rest);
    }

    fn text(mut self) -> String {
        if self.cut == 0 {
            self.head.extend(self.tail);
            return String::from_utf8_lossy_owned(self.head);
        }
        let tail: Vec<u8> = self.tail.into();
        format!(
            "{}\n[\u{2026} {} bytes left out \u{2026}]\n{}",
            String::from_utf8_lossy(&self.head),
            self.cut,
            String::from_utf8_lossy(&tail)
        )
    }
}

/// What the threads and the poller share.
#[derive(Debug, Default)]
struct State {
    /// Output not reported yet.
    fresh: Vec<u8>,
    /// All of it, for the model.
    all: Ends,
    /// The process, while it can be signalled.
    pid: Option<u32>,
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
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the state and wake the poller.
    fn update(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.lock();
        change(&mut state);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Stop everything the command started.
    fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        if let Some(pid) = state.pid.take() {
            os::kill(pid);
        }
        drop(state);
        self.room.notify_all();
    }

    /// Run `command` to its end (on a thread that lives as long as it does).
    fn run(self: &Arc<Self>, mut command: Command) -> io::Result<ExitStatus> {
        let (output, to) = io::pipe()?;
        command.stdout(to.try_clone()?).stderr(to);
        let mut child = {
            let mut state = self.lock();
            if state.stopped {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let child = command.spawn()?;
            state.pid = Some(child.id());
            child
        };
        // The command holds our copies of the pipe's writing end.
        drop(command);
        let shared = Arc::clone(self);
        spawn("output", move || shared.read(output))?;
        os::wait(&mut child)?;
        // Not yet reaped, so the id is still this process's: from here on
        // nobody signals it.
        self.lock().pid = None;
        child.wait()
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
            self.update(|s| {
                // What a command left running says later is read, so that it
                // goes on, and dropped.
                if !s.stopped {
                    s.all.push(&buffer[..n]);
                    s.fresh.extend_from_slice(&buffer[..n]);
                }
            });
            let full = |s: &mut State| s.fresh.len() > AHEAD && !s.stopped;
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
struct Job {
    shared: Arc<Shared>,
    limit: Duration,
    timeout: rt::Sleep,
    timed_out: bool,
    /// The command is done; its output has until then.
    grace: Option<rt::Sleep>,
    /// The start of a character cut by a read.
    partial: Vec<u8>,
    /// What is left to report once all output is.
    result: Option<ToolResult>,
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job").finish_non_exhaustive()
    }
}

impl Job {
    fn start(command: Command, limit: Duration) -> Self {
        let shared = Arc::<Shared>::default();
        let job = Arc::clone(&shared);
        let started = spawn("command", move || {
            let exit = job.run(command);
            job.update(|s| s.exit = Some(exit));
        });
        if let Err(e) = started {
            shared.update(|s| s.exit = Some(Err(e)));
        }
        Self {
            shared,
            limit,
            timeout: rt::sleep(limit),
            timed_out: false,
            grace: None,
            partial: Vec::new(),
            result: None,
        }
    }

    /// `fresh` as text; a character it ends in the middle of waits for the
    /// rest.
    fn text(&mut self, fresh: &[u8]) -> String {
        self.partial.extend_from_slice(fresh);
        let whole = match str::from_utf8(&self.partial) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => self.partial.len(),
        };
        let text = String::from_utf8_lossy(&self.partial[..whole]).into_owned();
        self.partial.drain(..whole);
        text
    }

    /// How it ended, as the model reads it; and a line for the user if it
    /// did not end well.
    fn finish(&self, all: Ends, exit: &io::Result<ExitStatus>) -> (ToolResult, Option<String>) {
        let note = match exit {
            _ if self.timed_out => Some(format!("stopped after {} s", self.limit.as_secs())),
            Ok(status) if status.success() => None,
            Ok(status) => Some(status.to_string()),
            Err(e) => Some(format!("could not run it: {e}")),
        };
        let mut text = all.text();
        let Some(note) = note else {
            if text.trim().is_empty() {
                "(no output)".clone_into(&mut text);
            }
            return (ToolResult::ok(text), None);
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let note = format!("[{note}]");
        text.push_str(&note);
        (ToolResult::error(text), Some(note))
    }
}

impl Running for Job {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        if let Some(result) = self.result.take() {
            return Poll::Ready(Progress::Done(result));
        }
        if !self.timed_out && poll(&mut self.timeout, cx) {
            self.timed_out = true;
            self.shared.stop();
        }
        let shared = Arc::clone(&self.shared);
        let mut state = shared.lock();
        if !state.fresh.is_empty() {
            let fresh = std::mem::take(&mut state.fresh);
            drop(state);
            shared.room.notify_all();
            // More may have come by now, and nobody would say so.
            cx.waker().wake_by_ref();
            let text = self.text(&fresh);
            return if text.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(Progress::Output(text))
            };
        }
        if state.exit.is_some() {
            let grace = self.grace.get_or_insert_with(|| rt::sleep(GRACE));
            if state.eof || self.timed_out || matches!(state.exit, Some(Err(_))) || poll(grace, cx)
            {
                state.stopped = true;
                let all = std::mem::take(&mut state.all);
                if let Some(exit) = state.exit.take() {
                    drop(state);
                    let (result, note) = self.finish(all, &exit);
                    return match note {
                        None => Poll::Ready(Progress::Done(result)),
                        Some(note) => {
                            self.result = Some(result);
                            Poll::Ready(Progress::Output(format!("\n{note}\n")))
                        }
                    };
                }
            }
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

fn poll(sleep: &mut rt::Sleep, cx: &mut Context<'_>) -> bool {
    std::pin::Pin::new(sleep).poll(cx).is_ready()
}

impl Drop for Job {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

#[cfg(unix)]
mod os {
    use super::{Child, Command, io};
    use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions};
    use std::os::unix::process::CommandExt as _;

    /// A session of its own: no terminal to ask or to get signals from.
    pub(super) fn detach(command: &mut Command) {
        // SAFETY: both are async-signal-safe system calls.
        unsafe {
            command.pre_exec(|| {
                process::setsid()?;
                // It must not outlive us, however we end. (The thread that
                // starts it, which this is about, waits for its end.)
                #[cfg(target_os = "linux")]
                process::set_parent_process_death_signal(Some(Signal::KILL))?;
                Ok(())
            });
        }
    }

    /// Wait for its end without reaping it.
    pub(super) fn wait(child: &mut Child) -> io::Result<()> {
        let id = Pid::from_child(child);
        loop {
            match process::waitid(
                WaitId::Pid(id),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Err(rustix::io::Errno::INTR) => {}
                r => return r.map(drop).map_err(Into::into),
            }
        }
    }

    /// Kill the session's processes (those that did not leave its group).
    pub(super) fn kill(pid: u32) {
        if let Some(pid) = Pid::from_raw(pid.cast_signed()) {
            let _ = process::kill_process_group(pid, Signal::KILL);
        }
    }
}

#[cfg(windows)]
mod os {
    use super::{Child, Command, Stdio, io};
    use std::os::windows::process::CommandExt as _;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub(super) fn detach(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    /// (Its id stays its own while we hold a handle on it.)
    pub(super) fn wait(child: &mut Child) -> io::Result<()> {
        child.wait().map(drop)
    }

    /// Kill the process and all its descendants.
    #[expect(clippy::disallowed_methods, reason = "what the OS has for it")]
    pub(super) fn kill(pid: u32) {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Run `script`: what was shown, and the answer.
    fn run(input: &str) -> (String, ToolResult) {
        let mut job = Shell::new(None).start(input);
        let mut shown = String::new();
        rt::run(std::future::poll_fn(|cx| {
            loop {
                match std::task::ready!(job.poll_progress(cx)) {
                    Progress::Output(text) => shown.push_str(&text),
                    Progress::Done(result) => return Poll::Ready((shown.clone(), result)),
                }
            }
        }))
    }

    fn script(script: &str) -> (String, ToolResult) {
        run(&format!("{{\"command\":{}}}", json::encode(script)))
    }

    #[test]
    fn output_and_status() {
        let (shown, result) = script("echo out; echo err >&2; printf '\u{4e16}'");
        assert_eq!(shown, "out\nerr\n\u{4e16}");
        assert_eq!(result, ToolResult::ok(shown));
        assert_eq!(script("true").1, ToolResult::ok("(no output)"));
        let (shown, result) = script("echo oh; exit 3");
        assert_eq!(result, ToolResult::error("oh\n[exit status: 3]"));
        assert_eq!(shown, "oh\n\n[exit status: 3]\n");
        assert!(run("{\"cmd\":1}").1.is_error);
    }

    #[test]
    fn no_terminal_and_no_input() {
        let (_, result) = script("cat; test -t 1 || echo piped; (: </dev/tty) 2>&- || echo none");
        assert_eq!(result, ToolResult::ok("piped\nnone\n"));
    }

    /// A session's commands run in its place, not in the hub's.
    #[test]
    fn a_place_of_its_own() {
        let var = |name: &str, value: &str| proto::Var {
            name: name.into(),
            value: value.into(),
        };
        let place = Place {
            cwd: "/".into(),
            env: vec![var("PATH", "/usr/bin:/bin"), var("MINE", "yes")],
        };
        let script = r#"{"command":"pwd; echo $MINE; echo ${CARGO_PKG_NAME-none}"}"#;
        let mut job = Shell::new(Some(place)).start(script);
        let result = loop {
            if let Progress::Done(r) = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx))) {
                break r;
            }
        };
        assert_eq!(result, ToolResult::ok("/\nyes\nnone\n"));
    }

    #[test]
    fn long_output_loses_its_middle() {
        let (shown, result) = script("seq 1 200000");
        let all: Vec<String> = (1..=200_000).map(|n| n.to_string()).collect();
        let all = format!("{}\n", all.join("\n"));
        assert_eq!(shown, all, "all of it is shown, in order");
        let [llm::Part::Text(text)] = &result.content[..] else {
            panic!("{result:?}");
        };
        let (head, rest) = text.split_once("\n[\u{2026} ").expect("a cut");
        let (cut, tail) = rest
            .split_once(" bytes left out \u{2026}]\n")
            .expect("how much");
        assert!(all.starts_with(head) && all.ends_with(tail));
        let cut: usize = cut.parse().expect("a number");
        assert_eq!(head.len() + cut + tail.len(), all.len());
        assert_eq!((head.len(), tail.len()), (KEEP, KEEP));
    }

    /// Whether a process still runs (a zombie does not).
    #[expect(clippy::disallowed_methods, reason = "real processes")]
    fn alive(pid: &str) -> bool {
        let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let stat = ps.expect("ps").stdout;
        !stat.trim_ascii().is_empty() && !stat.trim_ascii().starts_with(b"Z")
    }

    #[expect(clippy::disallowed_methods, reason = "real processes in real time")]
    fn gone(pid: &str) {
        let start = Instant::now();
        while alive(pid) {
            assert!(start.elapsed() < Duration::from_secs(10), "{pid} goes on");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_timeout_stops_the_whole_tree() {
        let (shown, result) = run(r#"{"command":"sleep 99 & echo $!; wait","timeout":1}"#);
        assert!(
            result.is_error && shown.ends_with("\n[stopped after 1 s]\n"),
            "{shown}"
        );
        gone(shown.lines().next().expect("a pid"));
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "real processes in real time")]
    fn what_it_leaves_running_does_not_hold_it_up() {
        let start = Instant::now();
        let (_, result) = script("sleep 7 & echo $!");
        assert!(start.elapsed() < Duration::from_secs(5), "waited for it");
        let [llm::Part::Text(pid)] = &result.content[..] else {
            panic!("{result:?}");
        };
        assert!(alive(pid.trim()), "it is the user's now");
        let _ = Command::new("kill").arg(pid.trim()).status();
    }

    #[test]
    fn dropping_it_stops_the_tree() {
        let mut job = Shell::new(None).start(r#"{"command":"sleep 99 & echo $!; wait"}"#);
        let first = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx)));
        let Progress::Output(pid) = first else {
            panic!("{first:?}");
        };
        assert!(alive(pid.trim()));
        drop(job);
        gone(pid.trim());
    }

    #[test]
    fn a_flood_is_held_back() {
        let mut job = Job::start(Shell::new(None).command("yes"), Duration::from_secs(60));
        let first = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx)));
        assert!(matches!(first, Progress::Output(_)));
        #[expect(clippy::disallowed_methods, reason = "real processes in real time")]
        thread::sleep(Duration::from_millis(50));
        let state = job.shared.lock();
        assert!(state.fresh.len() <= AHEAD + PIECE, "{}", state.fresh.len());
        assert!(state.all.head.len() + state.all.tail.len() <= 2 * KEEP);
    }

    #[test]
    fn ends_keep_the_ends() {
        bolero::check!().with_type::<Vec<u16>>().for_each(|sizes| {
            let (mut ends, mut all) = (Ends::default(), Vec::new());
            for &n in sizes.iter().take(12) {
                let from = all.len();
                all.extend((from..from + usize::from(n)).map(|i| (i % 251) as u8));
                ends.push(&all[from..]);
            }
            let tail: Vec<u8> = ends.tail.iter().copied().collect();
            assert!(all.starts_with(&ends.head) && all.ends_with(&tail));
            assert_eq!(ends.head.len() + ends.cut + tail.len(), all.len());
            assert_eq!(ends.head.len(), all.len().min(KEEP));
            assert_eq!(tail.len(), (all.len() - ends.head.len()).min(KEEP));
        });
    }
}
