//! `bash`, else `sh`; and process groups.

use std::io::{self, PipeWriter, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
pub(super) use std::process::Child;
use std::process::{Command, Stdio};

use super::log;
use super::{Run, Shell};
use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions};

/// Bytes of a command that go in one argument: Linux takes 128 KB.
const LONG: usize = 120 << 10;

pub(super) fn program() -> PathBuf {
    let bash = ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"];
    let there = |p: &&str| Path::new(p).exists();
    if bash.iter().any(there) { "bash" } else { "sh" }.into()
}

/// `bash` is there at once: nothing is started early.
#[derive(Debug, Default)]
pub(super) struct Early {}

#[expect(clippy::unused_self, reason = "elsewhere there is something in it")]
impl Early {
    pub(super) fn begin(&self, _: &Shell) {}

    pub(super) fn end(&self) {}

    /// Run `script`; a long one is in a file, which goes as the others do.
    #[expect(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
    #[expect(clippy::disallowed_methods, reason = "what this file is for")]
    pub(super) fn run(&self, shell: &Shell, script: &str) -> io::Result<Run> {
        let mut command = Command::new(shell.program);
        if let Some(place) = &shell.place {
            let env = place.env.iter().map(|v| (&v.name, &v.value));
            command.current_dir(&place.cwd).env_clear().envs(env);
        }
        let outputs = shell.outputs.as_deref().filter(|_| script.len() > LONG);
        let file = outputs.and_then(|dir| {
            let (path, mut file) = log::create(dir).ok()?;
            file.write_all(script.as_bytes()).ok()?;
            Some(path)
        });
        match file {
            Some(file) => command.arg(file),
            None => command.arg("-c").arg(script),
        };
        command.envs(super::VARS).stdin(Stdio::null());
        let outputs = shell.outputs.clone();
        Ok(Run::start(outputs, |to| Group::start(command, to)))
    }
}

/// A command's session: what it started and did not leave its group.
#[derive(Debug)]
pub(super) struct Group {
    id: Pid,
    /// See [`outlast_nobody`](Self::outlast_nobody).
    keeper: Option<Child>,
}

impl Group {
    /// Start `command` in a session of its own: no terminal to ask or to get
    /// signals from. All it says goes `to` there.
    fn start(mut command: Command, to: PipeWriter) -> io::Result<(Child, Self)> {
        command.stdout(to.try_clone()?).stderr(to);
        // SAFETY: only async-signal-safe system calls, and no allocation.
        unsafe {
            command.pre_exec(|| {
                alone()?;
                // It must not outlive us, however we end. (The thread that
                // starts it, which this is about, waits for its end.)
                #[cfg(target_os = "linux")]
                process::set_parent_process_death_signal(Some(Signal::KILL))?;
                #[cfg(target_os = "linux")]
                expendable();
                Ok(())
            });
        }
        let child = command.spawn()?;
        let id = Pid::from_child(&child);
        Ok((child, Self { id, keeper: None }))
    }

    pub(super) fn id(&self) -> u32 {
        self.id.as_raw_nonzero().get().cast_unsigned()
    }

    /// Kill all of it.
    pub(super) fn kill(&self) {
        let _ = process::kill_process_group(self.id, Signal::KILL);
    }

    /// What it left running is on its own.
    #[expect(clippy::unused_self, reason = "it lets go of the keeper")]
    pub(super) fn release(self) {}

    /// Have all of it killed when this process ends, however it does: a
    /// small one waits for that. (The signal above goes to the command's
    /// first process only, and macOS has none.) If it does not start, a hub
    /// that crashes may leave something behind.
    #[expect(clippy::disallowed_methods, reason = "a process is what it takes")]
    pub(super) fn outlast_nobody(&mut self) {
        let mut keeper = Command::new("/bin/sh");
        keeper
            .args(["-c", "read x || kill -KILL \"-$0\"", &self.id().to_string()])
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe system calls, and no allocation.
        unsafe { keeper.pre_exec(alone) };
        self.keeper = keeper.spawn().ok();
    }

    /// What the model runs to stop group `id`.
    pub(super) fn how_to_stop(id: u32) -> String {
        format!("kill -TERM -{id}")
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(keeper) = &mut self.keeper {
            // (Killed before its input closes, which `wait` does.)
            let _ = keeper.kill();
            let _ = keeper.wait();
        }
    }
}

/// In a new process: a session of its own, and none of our files.
fn alone() -> io::Result<()> {
    process::setsid()?;
    ipc::keep_files();
    Ok(())
}

/// When memory runs out, the kernel is to end commands and not the hub.
#[cfg(target_os = "linux")]
fn expendable() {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::WRONLY | OFlags::CLOEXEC;
    if let Ok(file) = open(c"/proc/self/oom_score_adj", flags, Mode::empty()) {
        // Counts as half of the memory. (Fails if it is more already.)
        let _ = rustix::io::write(&file, b"500");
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
