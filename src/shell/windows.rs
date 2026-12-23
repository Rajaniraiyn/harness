//! `PowerShell`; and job objects.

use std::borrow::Cow;
use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::{ChildExt as _, CommandExt as _};
use std::path::PathBuf;
use std::process::{Child, Command};

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED, ResumeThread};

/// Bytes of a command that go in one argument: there may be 32,767
/// characters in all, quotes twice.
pub(super) const LONG: usize = 14 << 10;

/// `PowerShell` 7 if it is there. (Its file may be a link only the system can
/// follow.)
#[expect(clippy::disallowed_methods, reason = "where programs are")]
pub(super) fn program() -> &'static str {
    let there = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("pwsh.exe").symlink_metadata().is_ok())
    });
    if there { "pwsh" } else { "powershell" }
}

/// Have `command` run `script`, which is in `file` if it is a long one, and
/// say what a shell elsewhere would.
pub(super) fn run(command: &mut Command, script: &str, file: Option<PathBuf>) {
    let script = file.map_or(Cow::Borrowed(script), |file| {
        let file = file.display().to_string().replace('\'', "''");
        format!(". ([scriptblock]::Create([IO.File]::ReadAllText('{file}')))").into()
    });
    // Its output is in the system's old code page otherwise.
    let before = "try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}";
    // It ends with 1 whatever the last program ended with.
    let after = "if ($?) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE } else { exit 1 }";
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{before}\n{script}\n{after}"));
}

/// A command's job: it and all its descendants. They end when the last
/// handle on it closes, so with this process at the latest.
#[derive(Debug)]
pub(super) struct Group {
    id: u32,
    job: OwnedHandle,
}

impl Group {
    /// Start `command` in a job of its own.
    pub(super) fn start(command: &mut Command) -> io::Result<(Child, Self)> {
        // SAFETY: no attributes (so the handle is not inherited), no name.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just made, and nobody else's.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        limit(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        // It begins once it is in the job: nothing it starts escapes.
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = command.spawn()?;
        // SAFETY: both handles are open.
        let joined =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
        // SAFETY: the handle is open.
        let begun = joined != 0
            && unsafe { ResumeThread(child.main_thread_handle().as_raw_handle()) } != u32::MAX;
        if !begun {
            let e = io::Error::last_os_error();
            let _ = child.kill();
            return Err(e);
        }
        let id = child.id();
        Ok((child, Self { id, job }))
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

/// Set the job's limits: these and no others.
fn limit(job: &OwnedHandle, flags: JOB_OBJECT_LIMIT) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: the handle is open, and the size is that of what the class
    // calls for.
    let done = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait for its end. (Its id stays its own while we hold a handle on it.)
pub(super) fn wait(child: &mut Child) -> io::Result<()> {
    child.wait().map(drop)
}
