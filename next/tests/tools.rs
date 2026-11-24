//! Built-in tools exercised through their public streams.

#![cfg(any(
    feature = "files",
    all(feature = "shell", any(windows, target_os = "linux"))
))]

use std::{
    env, fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use harness::{
    agent::{BoxStream, RawJson, Tool, ToolCx, ToolEvent, ToolOutcome},
    next, rt,
};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("harness-tools-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path.canonicalize().unwrap()),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => panic!("create test directory: {err}"),
            }
        }
    }

    fn context(&self, cap: usize) -> ToolCx {
        ToolCx::new(
            Arc::<Path>::from(self.0.as_path()),
            NonZeroUsize::new(cap).unwrap(),
        )
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn json(value: &serde_json::Value) -> RawJson {
    RawJson::try_from(value.to_string()).unwrap()
}

async fn collect(mut stream: BoxStream<'static, ToolEvent>) -> (Vec<u8>, ToolOutcome) {
    let mut streamed = Vec::new();
    let outcome = loop {
        match next(&mut stream).await.expect("one Done event") {
            ToolEvent::Output(bytes) => streamed.extend_from_slice(&bytes),
            ToolEvent::Done(outcome) => break outcome,
            event => panic!("unexpected event: {event:?}"),
        }
    };
    assert!(next(&mut stream).await.is_none());
    (streamed, outcome)
}

#[cfg(feature = "files")]
mod files {
    use super::{Directory, RawJson, Tool, ToolOutcome, collect, fs, json, rt};
    use harness::agent::files::{ListDir, ReadFile, WriteFile};
    use serde_json::json;

    fn run(tool: &dyn Tool, input: RawJson, dir: &Directory, cap: usize) -> ToolOutcome {
        let (streamed, done) = rt::block_on(collect(tool.call(input, dir.context(cap))));
        assert_eq!(streamed, [] as [u8; 0]);
        done
    }

    #[test]
    fn round_trip_and_caps() {
        let dir = Directory::new();
        let write = WriteFile::new();
        let read = ReadFile::new();
        let list = ListDir::new();
        assert!(write.spec().needs_approval);
        assert!(!read.spec().needs_approval);
        assert!(!list.spec().needs_approval);
        let path = "sub/é.txt";
        let result = run(
            &write,
            json(&json!({"path":path,"content":"A😀\nB"})),
            &dir,
            64,
        );
        assert!(!result.is_error, "{result:?}");
        assert_eq!(fs::read_to_string(dir.0.join(path)).unwrap(), "A😀\nB");
        let result = run(&read, json(&json!({"path":path})), &dir, 64);
        assert_eq!(result.output.as_str(), "A😀\nB");
        assert!(!result.is_error && !result.truncated);
        let result = run(&read, json(&json!({"path":path})), &dir, 3);
        assert_eq!(result.output.as_str(), "A");
        assert!(!result.is_error && result.truncated);

        fs::write(dir.0.join("z"), []).unwrap();
        fs::write(dir.0.join("a"), []).unwrap();
        let result = run(&list, RawJson::from_static(r#"{"path":"."}"#), &dir, 64);
        assert_eq!(result.output.as_str(), "a\nsub/\nz\n");
        assert!(!result.is_error && !result.truncated);
        let result = run(&list, RawJson::from_static(r#"{"path":"."}"#), &dir, 7);
        assert_eq!(result.output.as_str(), "a\nsub/\n");
        assert!(!result.is_error && result.truncated);

        fs::write(dir.0.join("bad"), [b'a', 0xff]).unwrap();
        let result = run(&read, RawJson::from_static(r#"{"path":"bad"}"#), &dir, 64);
        assert!(
            result.is_error && result.output.as_str().contains("bad"),
            "{result:?}"
        );
    }

    #[test]
    fn write_replaces_and_leaves_destination_intact_on_failure() {
        let dir = Directory::new();
        let write = WriteFile::new();
        let path = dir.0.join("target");
        fs::write(&path, "before").unwrap();
        let result = run(
            &write,
            RawJson::from_static(r#"{"path":"target","content":"after"}"#),
            &dir,
            64,
        );
        assert!(!result.is_error, "{result:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
        let result = run(
            &write,
            RawJson::from_static(r#"{"path":"target/child","content":"partial"}"#),
            &dir,
            64,
        );
        assert!(result.is_error, "{result:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn malformed_input_and_external_paths_are_refused() {
        let dir = Directory::new();
        let outside = Directory::new();
        fs::write(outside.0.join("target"), "untouched").unwrap();
        let write = WriteFile::new();
        let read = ReadFile::new();
        for path in [
            "../target",
            "new/../target",
            "C:target",
            r"C:\target",
            r"\\server\target",
            outside.0.join("target").to_str().unwrap(),
        ] {
            assert!(
                run(&read, json(&json!({"path":path})), &dir, 64).is_error,
                "{path}"
            );
            assert!(
                run(
                    &write,
                    json(&json!({"path":path,"content":"wrong"})),
                    &dir,
                    64
                )
                .is_error,
                "{path}"
            );
        }
        for input in [
            "[]",
            "{}",
            r#"{"path":1}"#,
            r#"{"path":"a"}"#,
            r#"{"path":"a","content":false}"#,
        ] {
            assert!(
                run(&write, RawJson::from_static(input), &dir, 64).is_error,
                "{input}"
            );
        }
        assert_eq!(
            fs::read_to_string(outside.0.join("target")).unwrap(),
            "untouched"
        );
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn refuses_intermediate_and_final_symlinks() {
        #[cfg(unix)]
        use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
        #[cfg(windows)]
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let dir = Directory::new();
        let outside = Directory::new();
        let target = outside.0.join("target");
        fs::write(&target, "untouched").unwrap();
        for result in [
            symlink_dir(&outside.0, dir.0.join("dir_link")),
            symlink_file(&target, dir.0.join("file_link")),
        ] {
            if let Err(err) = result {
                assert!(
                    matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                    ) || cfg!(windows) && err.raw_os_error() == Some(1314),
                    "{err}"
                );
                eprintln!("symlink creation refused by the host: {err}");
                return;
            }
        }
        for path in ["dir_link/target", "file_link"] {
            assert!(run(&ReadFile::new(), json(&json!({"path":path})), &dir, 64).is_error);
            assert!(
                run(
                    &WriteFile::new(),
                    json(&json!({"path":path,"content":"wrong"})),
                    &dir,
                    64
                )
                .is_error
            );
        }
        assert!(
            run(
                &WriteFile::new(),
                RawJson::from_static(r#"{"path":"dir_link/new/target","content":"wrong"}"#),
                &dir,
                64
            )
            .is_error
        );
        assert!(
            run(
                &ListDir::new(),
                RawJson::from_static(r#"{"path":"dir_link"}"#),
                &dir,
                64
            )
            .is_error
        );
        assert!(!outside.0.join("new").exists());
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    }
}

#[cfg(all(feature = "shell", any(windows, target_os = "linux")))]
mod shell {
    use super::{Directory, RawJson, Tool, collect, env, json, next, rt};
    use harness::agent::{ToolEvent, shell::Shell};
    use serde_json::json;
    use std::{
        future::{Future, poll_fn},
        io::{self, Read, Write},
        pin::pin,
        task::Waker,
        time::Duration,
    };

    const MARKER: &str = "TOOLS_PID=";

    fn fixture_input(name: &str, dir: &Directory) -> RawJson {
        json(
            &json!({"argv":[env::current_exe().unwrap(), "--exact", name, "--nocapture", "--", dir.0]}),
        )
    }

    #[test]
    fn streams_both_pipes_in_workdir_and_reports_nonzero_exit() {
        let dir = Directory::new();
        let shell = Shell::new();
        assert!(shell.spec().needs_approval);
        rt::block_on(deadline(async {
            let stream = shell.call(
                fixture_input("shell::fixture_output", &dir),
                dir.context(1024),
            );
            let (bytes, done) = collect(stream).await;
            let output = String::from_utf8(bytes).unwrap();
            assert!(
                output.contains("from stdout; & *") && output.contains("from stderr"),
                "{output:?}"
            );
            assert!(done.output.as_str().starts_with(&output));
            assert!(done.output.as_str().contains("37"), "{done:?}");
            assert!(done.is_error && !done.truncated);
        }));
    }

    #[test]
    fn removed_variables_never_reach_the_command() {
        let dir = Directory::new();
        // PATH is always inherited, so its absence shows the removal took effect.
        let shell = Shell::new().env_remove("PATH");
        rt::block_on(deadline(async {
            let stream = shell.call(fixture_input("shell::fixture_env", &dir), dir.context(64));
            let (bytes, done) = collect(stream).await;
            let output = String::from_utf8(bytes).unwrap();
            assert!(
                output.contains(
                    "PATH unset
"
                ),
                "{output:?}"
            );
            assert!(!done.is_error, "{done:?}");
        }));
    }

    #[test]
    fn keeps_utf8_tail_and_reports_spawn_and_input_failures() {
        let dir = Directory::new();
        let shell = Shell::new();
        rt::block_on(deadline(async {
            let stream = shell.call(fixture_input("shell::fixture_tail", &dir), dir.context(18));
            let (bytes, done) = collect(stream).await;
            assert!(bytes.ends_with("😀OK\n".as_bytes()));
            assert!(done.output.as_str().starts_with("OK\n"), "{done:?}");
            assert!(!done.is_error && done.truncated);
            let missing = dir.0.join("does-not-exist.exe");
            let (output, done) =
                collect(shell.call(json(&json!({"argv":[missing]})), dir.context(64))).await;
            assert!(output.is_empty() && done.is_error && done.output.as_str().contains("spawn"));
            let (output, done) =
                collect(shell.call(RawJson::from_static(r#"{"argv":[13]}"#), dir.context(64)))
                    .await;
            assert!(output.is_empty() && done.is_error && done.output.as_str().contains("argv"));
        }));
    }

    #[test]
    fn dropping_a_live_stream_kills_its_child() {
        let dir = Directory::new();
        let shell = Shell::new();
        rt::block_on(deadline(async {
            let mut stream =
                shell.call(fixture_input("shell::fixture_live", &dir), dir.context(64));
            let mut output = Vec::new();
            let pid = loop {
                let Some(ToolEvent::Output(bytes)) = next(&mut stream).await else {
                    panic!("fixture exited without announcing its PID");
                };
                output.extend_from_slice(&bytes);
                if let Some(pid) = std::str::from_utf8(&output)
                    .unwrap()
                    .split_inclusive('\n')
                    .find_map(|line| {
                        line.strip_prefix(MARKER)?
                            .strip_suffix('\n')?
                            .parse::<u32>()
                            .ok()
                    })
                {
                    break pid;
                }
            };
            let mut watch = watch(pid);
            assert!(
                watch
                    .poll_ready(&mut std::task::Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            drop(stream);
            poll_fn(|cx| watch.poll_ready(cx)).await.unwrap();
        }));
    }

    fn fixture_dir() -> Option<std::path::PathBuf> {
        let mut args = env::args_os().skip(1).rev();
        let dir = std::path::PathBuf::from(args.next()?);
        (args.next().as_deref() == Some(std::ffi::OsStr::new("--")) && dir.is_absolute())
            .then_some(dir)
    }

    #[test]
    fn fixture_output() {
        let Some(dir) = fixture_dir() else { return };
        assert_eq!(env::current_dir().unwrap().canonicalize().unwrap(), dir);
        assert_eq!(io::stdin().read(&mut [0]).unwrap(), 0);
        let mut stdout = io::stdout().lock();
        stdout.write_all(b"from stdout; & *\n").unwrap();
        stdout.flush().unwrap();
        let mut stderr = io::stderr().lock();
        stderr.write_all(b"from stderr\n").unwrap();
        stderr.flush().unwrap();
        std::process::exit(37);
    }

    #[test]
    fn fixture_env() {
        if fixture_dir().is_some() {
            let state = if env::var_os("PATH").is_some() {
                "set"
            } else {
                "unset"
            };
            println!("PATH {state}");
            std::process::exit(0);
        }
    }

    #[test]
    fn fixture_tail() {
        if fixture_dir().is_some() {
            let mut out = io::stdout().lock();
            out.write_all("more text 😀OK\n".as_bytes()).unwrap();
            out.flush().unwrap();
            std::process::exit(0);
        }
    }

    #[test]
    fn fixture_live() {
        if fixture_dir().is_some() {
            let mut out = io::stdout().lock();
            writeln!(out, "\n{MARKER}{}", std::process::id()).unwrap();
            out.flush().unwrap();
            loop {
                std::thread::park();
            }
        }
    }

    async fn deadline<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut timer = pin!(rt::sleep(Duration::from_secs(30)));
        poll_fn(|cx| {
            assert!(timer.as_mut().poll(cx).is_pending(), "shell test timed out");
            future.as_mut().poll(cx)
        })
        .await
    }

    #[cfg(target_os = "linux")]
    fn watch(pid: u32) -> rt::Ready<std::os::fd::OwnedFd> {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        let handle = pidfd_open(Pid::from_raw(pid as i32).unwrap(), PidfdFlags::empty()).unwrap();
        rt::Ready::new(handle, rt::Interest::Read, rt::Qos::Default).unwrap()
    }

    #[cfg(windows)]
    fn watch(pid: u32) -> rt::Ready<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Storage::FileSystem::SYNCHRONIZE, System::Threading::OpenProcess,
        };
        // SAFETY: the PID names a live child and the handle is used only for waiting.
        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: a non-null result from OpenProcess belongs to this caller.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        rt::Ready::new(handle, rt::Interest::Read, rt::Qos::Default).unwrap()
    }
}
