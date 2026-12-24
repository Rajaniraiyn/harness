//! `PowerShell`; and job objects.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{self, PipeReader, PipeWriter, Write as _};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use ipc::process::{Process, Start, hurry};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS,
    JobObjectAssociateCompletionPortInformation, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_NEW_PROCESS;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, INFINITE, OpenProcess, PROCESS_SET_INFORMATION,
};

use super::log::Log;
use super::{Run, Shell};

/// `PowerShell` 7 if it is there, and its file. (Which may be a link only the
/// system can follow.)
#[expect(clippy::disallowed_methods, reason = "where programs are")]
pub(super) fn program() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let find = |name| {
        let mut files = std::env::split_paths(&path).map(|dir| dir.join(name));
        files.find(|file| file.symlink_metadata().is_ok())
    };
    find("pwsh.exe")
        .or_else(|| find("powershell.exe"))
        .unwrap_or_else(|| "powershell.exe".into())
}

/// A shell to start.
#[derive(Debug)]
pub(super) struct Command {
    program: &'static Path,
    cwd: Option<PathBuf>,
    env: Vec<u16>,
    input: PipeReader,
}

/// Shells that have yet to be told their command, and what tells them. The
/// longest there is first.
#[derive(Debug, Default)]
pub(super) struct Early(Mutex<VecDeque<(Run, PipeWriter)>>);

impl Early {
    fn lock(&self) -> MutexGuard<'_, VecDeque<(Run, PipeWriter)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The model is writing a command.
    pub(super) fn begin(&self, shell: &Shell) {
        if let Ok(early) = start(shell) {
            self.lock().push_back(early);
        }
    }

    /// No more are to come.
    pub(super) fn end(&self) {
        self.lock().clear();
    }

    pub(super) fn run(&self, shell: &Shell, script: &str) -> io::Result<Run> {
        // It ends as it would in a shell elsewhere: with what its last program
        // ended with.
        let after =
            "if ($?) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE } else { exit 1 }";
        let script = format!("{script}\n{after}");
        let early = self.lock().pop_front();
        let (run, mut input) = early.map_or_else(|| start(shell), Ok)?;
        // (It may be more than the pipe holds until it is read.)
        super::spawn("input", move || drop(input.write_all(script.as_bytes())))?;
        Ok(run)
    }
}

/// A shell that runs what comes in at the other end.
fn start(shell: &Shell) -> io::Result<(Run, PipeWriter)> {
    let (input, to) = io::pipe()?;
    let mut env = Vec::new();
    let mut add = |name: &OsStr, value: &OsStr| {
        env.extend(name.encode_wide());
        env.push(u16::from(b'='));
        env.extend(value.encode_wide().chain([0]));
    };
    let ours = |name: &OsStr| {
        super::VARS
            .iter()
            .any(|(n, _)| name.eq_ignore_ascii_case(n))
    };
    if let Some(place) = &shell.place {
        for v in place.env.iter().filter(|v| !ours(v.name.as_ref())) {
            add(v.name.as_ref(), v.value.as_ref());
        }
    } else {
        for (name, value) in std::env::vars_os().filter(|(name, _)| !ours(name)) {
            add(&name, &value);
        }
    }
    for (name, value) in super::VARS {
        add(name.as_ref(), value.as_ref());
    }
    env.push(0);
    let command = Command {
        program: shell.program,
        cwd: shell.place.as_ref().map(|place| place.cwd.clone().into()),
        env,
        input,
    };
    Ok((Run::start(command, Log::new(shell.outputs.clone())), to))
}

/// A command's job: it and all its descendants. They end when the last
/// handle on it closes, so with this process at the latest.
#[derive(Debug)]
pub(super) struct Group {
    id: u32,
    job: OwnedHandle,
}

impl Group {
    /// Start `command` in a job of its own. All it says goes `to` there.
    #[expect(clippy::needless_pass_by_value, reason = "its pipes are to be closed")]
    pub(super) fn start(command: Command, to: PipeWriter) -> io::Result<(Process, Self)> {
        // Its output is in the system's old code page otherwise.
        const READ: &str = "-NoLogo -NoProfile -NonInteractive -Command \"\
            try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}; \
            . ([scriptblock]::Create([IO.StreamReader]::new([Console]::OpenStandardInput()).ReadToEnd()))\"";
        // SAFETY: no attributes (so the handle is not inherited), no name.
        let job = own(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        limit(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        if let Some(news) = news() {
            let tell = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: std::ptr::null_mut(),
                CompletionPort: news.as_raw_handle(),
            };
            set(&job, JobObjectAssociateCompletionPortInformation, &tell)?;
        }
        let process = Start {
            program: command.program,
            arguments: READ,
            cwd: command.cwd.as_deref(),
            env: Some(&command.env),
            input: command.input.as_handle(),
            output: Some(to.as_handle()),
            job: Some(job.as_handle()),
            flags: CREATE_NO_WINDOW,
        }
        .start()?;
        let id = process.id();
        Ok((process, Self { id, job }))
    }

    pub(super) fn id(&self) -> u32 {
        self.id
    }

    /// Kill all of it.
    pub(super) fn kill(&self) {
        // SAFETY: the handle is open.
        let _ = unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }

    /// What it left running is on its own.
    pub(super) fn release(self) {
        let _ = limit(&self.job, 0);
    }

    /// The job sees to it already.
    #[expect(clippy::unused_self, reason = "as elsewhere")]
    #[expect(clippy::needless_pass_by_ref_mut, reason = "as elsewhere")]
    pub(super) fn outlast_nobody(&mut self) {}

    /// What the model runs to stop group `id`.
    pub(super) fn how_to_stop(id: u32) -> String {
        format!("taskkill /T /F /PID {id}")
    }
}

/// What a call returned that makes handles.
fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just made, and nobody else's.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Set the job's limits: these and no others.
fn limit(job: &OwnedHandle, flags: JOB_OBJECT_LIMIT) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
    set(job, JobObjectExtendedLimitInformation, &limits)
}

/// `to` has to be what `what` calls for.
fn set<T>(job: &OwnedHandle, what: JOBOBJECTINFOCLASS, to: &T) -> io::Result<()> {
    let (to, size) = (std::ptr::from_ref(to).cast(), size_of::<T>() as u32);
    // SAFETY: the handle is open, and so many bytes are there.
    if unsafe { SetInformationJobObject(job.as_raw_handle(), what, to, size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Where jobs tell of each new process in them, which is to [`hurry`]: it is
/// what takes the time.
fn news() -> Option<&'static OwnedHandle> {
    static NEWS: OnceLock<Option<OwnedHandle>> = OnceLock::new();
    let news = NEWS.get_or_init(|| {
        let nothing = std::ptr::null_mut();
        // SAFETY: a new one, for no file.
        let port = own(unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, nothing, 0, 1) });
        let port = port.ok()?;
        let listens = port.try_clone().ok()?;
        super::spawn("hurry", move || listen(&listens)).ok()?;
        Some(port)
    });
    news.as_ref()
}

/// One thread does it for all jobs, and sleeps while nothing starts.
fn listen(news: &OwnedHandle) {
    loop {
        let (mut what, mut key, mut about) = (0, 0, std::ptr::null_mut());
        // SAFETY: the port is open, and the rest is written to.
        let told = unsafe {
            GetQueuedCompletionStatus(
                news.as_raw_handle(),
                &raw mut what,
                &raw mut key,
                &raw mut about,
                INFINITE,
            )
        };
        if told != 0 && what == JOB_OBJECT_MSG_NEW_PROCESS {
            // (No pointer, but which process.)
            let id = about.addr() as u32;
            // SAFETY: only asks.
            if let Ok(new) = own(unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, id) }) {
                hurry(new.as_handle());
            }
        }
    }
}

/// Wait for its end. (Its id stays its own while we hold a handle on it.)
pub(super) fn wait(child: &mut Process) -> io::Result<()> {
    child.wait().map(drop)
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "a real environment")]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock};

    use agent::Tool as _;
    use llm::ToolResult;

    use crate::shell::Shell;
    use crate::shell::testing::{input, run_in, text, var};

    fn run(shell: &Shell, script: &str) -> ToolResult {
        run_in(shell, &input(script, "")).1
    }

    static OLD: LazyLock<PathBuf> = LazyLock::new(|| {
        let system = std::env::var_os("SystemRoot").unwrap();
        Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe")
    });

    /// What `script` says and whether it failed, in both `PowerShell`s, and
    /// in one that waited for it.
    fn said(script: &str) -> [(String, bool); 2] {
        let said = |program: Option<&'static Path>| {
            let mut shell = Shell::new(None, None);
            shell.program = program.unwrap_or(shell.program);
            shell.expect();
            let result = run(&shell, script);
            assert!(shell.early.lock().is_empty());
            (text(&result).replace("\r\n", "\n"), result.is_error)
        };
        std::thread::scope(|s| {
            let old = s.spawn(|| said(Some(&OLD)));
            [said(None), old.join().unwrap()]
        })
    }

    #[test]
    fn output_is_unicode() {
        for said in said("echo '\u{e9}\u{4e16}'; 'b'") {
            assert_eq!(said, ("\u{e9}\u{4e16}\nb\n".into(), false));
        }
    }

    #[test]
    fn a_program_that_fails_is_told() {
        for (text, failed) in said("'oh'; cmd /c 'exit 7'") {
            assert!(failed && text.ends_with("[exit code: 7]"), "{text}");
        }
    }

    #[test]
    fn an_error_is_told() {
        for (text, failed) in said("Get-Item nowhere") {
            assert!(failed && text.contains("nowhere"), "{text}");
            assert!(text.ends_with("[exit code: 1]"), "{text}");
        }
    }

    #[test]
    fn what_is_no_script_is_told() {
        for (text, failed) in said("if (") {
            assert!(failed && text.contains("if ("), "{text}");
        }
    }

    /// Longer than a command line; and nothing is left for programs to read.
    #[test]
    fn a_long_one_is_all_there_is_to_read() {
        let lines = "'$a' \"b\"\n".repeat(20_000);
        let script = format!("$x = @'\n{lines}'@\n$x.Length; cmd /c 'findstr x & echo end'");
        for said in said(&script) {
            assert_eq!(said, ("179999\nend\n".into(), false));
        }
    }

    /// It runs in its session's place, with the variables of that and ours.
    #[test]
    fn a_place_of_its_own() {
        let mut env: Vec<_> = std::env::vars().map(|(n, v)| var(&n, &v)).collect();
        env.extend([var("MINE", "yes"), var("term", "xterm")]);
        let cwd = std::env::var("SystemRoot").unwrap();
        let place = proto::Open {
            cwd: cwd.clone(),
            env,
        };
        let shell = Shell::new(Some(Arc::new(place)), None);
        let result = run(&shell, "\"$PWD $env:MINE $env:TERM\"");
        let want = format!("{cwd} yes dumb\r\n");
        assert!(text(&result).eq_ignore_ascii_case(&want), "{result:?}");
    }

    /// One whose command did not come is not used for the next.
    #[test]
    fn a_wait_ends() {
        let shell = Shell::new(None, None);
        shell.expect();
        shell.settle();
        assert!(shell.early.lock().is_empty());
        assert_eq!(run(&shell, "1 + 1"), ToolResult::ok("2\r\n"));
    }
}
