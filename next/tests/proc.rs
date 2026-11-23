//! Real subprocesses exercise the public process API on Windows and Linux.

#![cfg(any(windows, target_os = "linux"))]

use std::{
    env,
    future::{Future, poll_fn},
    io::{self, Read, Write},
    pin::{Pin, pin},
    process::ExitStatus,
    task::{Context, Poll, Waker},
    time::Duration,
};

use harness::{
    next,
    proc::{Child, Command, Pipe, Stdin},
    rt,
};

const FIXTURE: &str = "HARNESS_PROC_FIXTURE";
const LARGE: usize = 4 * 1024 * 1024;
const MARKER: &[u8] = b"PROC_OUTPUT\n";
const ARGS: &[&str] = &["", "white space\\", "quote\"here", "two\\\\\"slashes", "λ"];

#[test]
fn process_contract() {
    rt::block_on(with_deadline("process contract", async {
        streams().await;
        arguments_and_environment().await;
        early_stdin_close().await;
        round_trip().await;
        tree(TreeAction::Kill).await;
        tree(TreeAction::Drop).await;
        #[cfg(unix)]
        tree(TreeAction::Terminate).await;
        drain_bound().await;
        #[cfg(unix)]
        thread_census().await;
    }));
    #[cfg(windows)]
    windows_terminate();
}

async fn streams() {
    let bytes = vec![b'I'; LARGE];
    let mut cmd = fixture_command("flood");
    cmd.stdin(Stdin::Bytes(bytes.clone().into()));
    let (status, stdout, stderr) = collect(cmd.spawn().unwrap()).await;
    assert_eq!(status.code(), Some(37));
    let output = output_after_marker(&stdout);
    assert_eq!(output.len(), LARGE * 2);
    assert!(output[..LARGE].iter().all(|&b| b == b'O'));
    assert_eq!(&output[LARGE..], bytes);
    assert_eq!(stderr.len(), LARGE);
    assert!(stderr.iter().all(|&b| b == b'E'));
}

async fn round_trip() {
    #[cfg(unix)]
    let (mut cmd, text) = (Command::new("cat"), b"feed\n".as_slice());
    #[cfg(windows)]
    let (mut cmd, text) = {
        let mut command = Command::new("findstr");
        command.arg("feed");
        (command, b"feed\r\n".as_slice())
    };
    cmd.stdin(Stdin::Bytes(text.into()));
    let (status, stdout, stderr) = collect(cmd.spawn().unwrap()).await;
    assert!(status.success(), "{status:?}");
    assert_eq!(stdout, text);
    assert_eq!(stderr, [] as [u8; 0]);
}

async fn arguments_and_environment() {
    let dir = env::temp_dir().canonicalize().unwrap();
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .env("PROC_CLEARED", "present")
        .env_clear()
        .env(FIXTURE, "arguments")
        .env("PROC_DIRECTORY", &dir)
        .env("PROC_OVERRIDE", "first")
        .env("PROC_OVERRIDE", "last")
        .current_dir(&dir)
        .args(["--exact", "fixture", "--nocapture", "--"])
        .args(ARGS);
    let (status, stdout, stderr) = collect(command.spawn().unwrap()).await;
    assert!(
        status.success(),
        "{status:?}\n{}\n{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
}

async fn early_stdin_close() {
    let mut cmd = fixture_command("close-input");
    cmd.stdin(Stdin::Bytes(vec![b'I'; LARGE].into()));
    let (status, _, _) = collect(cmd.spawn().unwrap()).await;
    assert!(status.success(), "{status:?}");
}

#[derive(Clone, Copy, Debug)]
enum TreeAction {
    Kill,
    Drop,
    Terminate,
}

async fn tree(action: TreeAction) {
    let mut child = fixture_command("tree").spawn().unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let grandchild = descendant(&mut pipe).await;
    let mut parent = watch(child.id());
    let mut descendant = watch(grandchild);
    {
        let mut cancelled = pin!(child.wait());
        assert!(
            cancelled
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    // Poll a separate wait after cancelling the previous one.
    match action {
        TreeAction::Kill => {
            child.kill().unwrap();
            assert!(!child.wait().await.unwrap().success());
        }
        TreeAction::Terminate => {
            child.terminate().unwrap();
            assert!(!child.wait().await.unwrap().success());
        }
        TreeAction::Drop => drop(child),
    }
    wait_for_exit(&mut parent).await;
    wait_for_exit(&mut descendant).await;
}

async fn drain_bound() {
    let mut child = fixture_command("tree-exit").spawn().unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let grandchild = descendant(&mut pipe).await;
    let mut descendant = watch(grandchild);
    // A quiet, live descendant still owns stdout. The pipe must close by itself
    // even though this code has never polled Child::wait.
    assert!(next(&mut pipe).await.is_none());
    let status = child.wait().await.unwrap();
    assert!(status.success(), "{status:?}");
    assert_eq!(child.wait().await.unwrap(), status);
    assert!(
        descendant
            .poll_ready(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    // Killing on drop must still reach the group, even after a successful wait.
    drop(child);
    wait_for_exit(&mut descendant).await;
}

async fn descendant(pipe: &mut Pipe) -> u32 {
    let mut bytes = Vec::new();
    loop {
        let chunk = next(pipe).await.expect("fixture closed stdout").unwrap();
        bytes.extend_from_slice(&chunk);
        if let Some(line) = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .find_map(|line| {
                line.strip_prefix("PROC_DESCENDANT=")
                    .and_then(|id| id.parse().ok())
            })
            && bytes.ends_with(b"\n")
            && bytes.windows(11).any(|w| w == b"PROC_READY\n")
        {
            return line;
        }
    }
}

#[cfg(unix)]
type ExitWatch = rt::Ready<std::os::fd::OwnedFd>;
#[cfg(windows)]
type ExitWatch = rt::Ready<std::os::windows::io::OwnedHandle>;

fn watch(pid: u32) -> ExitWatch {
    #[cfg(unix)]
    let handle = {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        pidfd_open(Pid::from_raw(pid as i32).unwrap(), PidfdFlags::empty()).unwrap()
    };
    #[cfg(windows)]
    let handle = {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Storage::FileSystem::SYNCHRONIZE, System::Threading::OpenProcess,
        };
        // SAFETY: pid is the ID of a running fixture, and the handle is used only for waiting.
        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: a non-null handle from OpenProcess is owned by the caller.
        unsafe { OwnedHandle::from_raw_handle(handle) }
    };
    rt::Ready::new(handle, rt::Interest::Read, rt::Qos::Default).unwrap()
}

async fn wait_for_exit(watch: &mut ExitWatch) {
    poll_fn(|cx| watch.poll_ready(cx)).await.unwrap();
}

#[cfg(windows)]
fn windows_terminate() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::{
        Console::GetConsoleProcessList, Threading::CREATE_NEW_CONSOLE,
    };

    let mut ids = [0];
    // SAFETY: ids has exactly one writable element, as specified.
    if unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 1) } == 0 {
        // A headless test runner has no console to send console control events to.
        let output = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "fixture", "--nocapture"])
            .env(FIXTURE, "console-supervisor")
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "console fixture failed: {output:?}"
        );
    } else {
        rt::block_on(with_deadline("console break", tree(TreeAction::Terminate)));
    }
}

#[cfg(unix)]
async fn thread_census() {
    let before = testkit::threads().unwrap();
    let mut child = fixture_command("tree").spawn().unwrap();
    let _ = descendant(child.stdout.as_mut().unwrap()).await;
    testkit::assert_no_new_threads(&before, "live proc tree");
    child.kill().unwrap();
    assert!(!child.wait().await.unwrap().success());
}

async fn collect(mut child: Child) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    let mut stdout = pin!(drain(child.stdout.take().unwrap()));
    let mut stderr = pin!(drain(child.stderr.take().unwrap()));
    let mut wait = pin!(child.wait());
    let (mut out, mut err, mut exit) = (None, None, None);
    poll_fn(|cx| {
        poll_once(stdout.as_mut(), &mut out, cx);
        poll_once(stderr.as_mut(), &mut err, cx);
        poll_once(wait.as_mut(), &mut exit, cx);
        if out.is_some() && err.is_some() && exit.is_some() {
            Poll::Ready((
                exit.take().unwrap().unwrap(),
                out.take().unwrap(),
                err.take().unwrap(),
            ))
        } else {
            Poll::Pending
        }
    })
    .await
}

fn poll_once<F: Future>(future: Pin<&mut F>, result: &mut Option<F::Output>, cx: &mut Context<'_>) {
    if result.is_none()
        && let Poll::Ready(value) = future.poll(cx)
    {
        *result = Some(value);
    }
}

async fn drain(mut pipe: Pipe) -> Vec<u8> {
    let mut result = Vec::new();
    while let Some(chunk) = next(&mut pipe).await {
        let chunk = chunk.unwrap();
        assert!(!chunk.is_empty() && chunk.len() <= 64 * 1024);
        result.extend_from_slice(&chunk);
    }
    result
}

async fn with_deadline<F: Future>(label: &str, future: F) -> F::Output {
    let mut deadline = pin!(rt::sleep(Duration::from_secs(15)));
    let mut future = pin!(future);
    poll_fn(|cx| {
        assert!(deadline.as_mut().poll(cx).is_pending(), "{label} timed out");
        future.as_mut().poll(cx)
    })
    .await
}

fn output_after_marker(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .windows(MARKER.len())
        .position(|window| window == MARKER)
        .unwrap();
    &bytes[start + MARKER.len()..]
}

fn fixture_command(mode: &str) -> Command {
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args(["--exact", "fixture", "--nocapture"])
        .env(FIXTURE, mode);
    cmd
}

#[test]
fn fixture() {
    match env::var(FIXTURE).as_deref() {
        Ok("arguments") => {
            let args: Vec<_> = env::args_os()
                .skip_while(|arg| arg != "--")
                .skip(1)
                .collect();
            assert_eq!(args, ARGS);
            assert!(env::var_os("PROC_CLEARED").is_none());
            assert_eq!(env::var("PROC_OVERRIDE").unwrap(), "last");
            assert_eq!(
                env::current_dir()
                    .unwrap()
                    .canonicalize()
                    .unwrap()
                    .as_os_str(),
                env::var_os("PROC_DIRECTORY").unwrap()
            );
        }
        Ok("close-input") => std::process::exit(0),
        Ok("flood") => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(MARKER).unwrap();
            stdout.write_all(&vec![b'O'; LARGE]).unwrap();
            stdout.flush().unwrap();
            io::stderr().lock().write_all(&vec![b'E'; LARGE]).unwrap();
            let mut input = Vec::new();
            io::stdin().read_to_end(&mut input).unwrap();
            stdout.write_all(&input).unwrap();
            stdout.flush().unwrap();
            std::process::exit(37);
        }
        Ok("tree" | "tree-exit") => fixture_tree(),
        Ok("descendant") => {
            writeln!(io::stdout(), "PROC_READY").unwrap();
            loop {
                std::thread::park();
            }
        }
        #[cfg(windows)]
        Ok("console-supervisor") => {
            rt::block_on(with_deadline(
                "supervised console break",
                tree(TreeAction::Terminate),
            ));
        }
        _ => {}
    }
}

fn fixture_tree() {
    // The grandchild inherits both writable pipe ends and its parent's group.
    let mut child = std::process::Command::new(env::current_exe().unwrap())
        .args(["--exact", "fixture", "--nocapture"])
        .env(FIXTURE, "descendant")
        .spawn()
        .unwrap();
    writeln!(io::stdout(), "PROC_DESCENDANT={}", child.id()).unwrap();
    if env::var(FIXTURE).as_deref() == Ok("tree-exit") {
        std::process::exit(0);
    }
    child.wait().unwrap();
}
