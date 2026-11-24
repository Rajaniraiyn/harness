//! The CLI end to end through its binary, in piped mode: arguments, the prompt-to-answer path
//! on the echo provider, `ping` against a loopback server, and the idle thread census.
//!
//! The interactive paths (keys, repaint, mentions) are the editor's and terminal's own tests
//! plus `walking_skeleton` on a real console.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    process::{Command, Output, Stdio},
    thread,
};

/// The CLI with an environment that cannot steer it.
fn harness() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_harness"));
    command
        .env_remove("HARNESS_MODEL")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY");
    command
}

/// Runs the CLI on `args` with `stdin` as its standard input.
fn run(args: &[&str], stdin: &str) -> Output {
    let mut child = harness()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn harness");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for harness")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8 output")
}

#[test]
fn version_and_help_return_before_anything_opens() {
    let version = run(&["--version"], "");
    assert!(version.status.success());
    assert_eq!(
        text(&version.stdout),
        format!("harness {}\n", env!("CARGO_PKG_VERSION"))
    );

    let help = run(&["-h"], "");
    assert!(help.status.success());
    let help = text(&help.stdout);
    assert!(help.contains("Usage: harness"), "{help}");
    assert!(
        !help.contains("HARNESS_MODEL"),
        "no environment knob: {help}"
    );

    let ping = run(&["help", "ping"], "");
    assert!(text(&ping.stdout).contains("Usage: harness ping"));
}

#[test]
fn usage_errors_exit_with_status_two() {
    for args in [
        &["--modle", "echo"][..],
        &["-m", "bare"],
        &["-m", "nope:x"],
        &["--base", "http://localhost/"],
        &["ping"],
        &["ping", "-c", "0", "h"],
        &["one", "two"],
    ] {
        let out = run(args, "");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(text(&out.stderr).starts_with("error: "), "{args:?}");
    }
    let typo = run(&["--modle", "echo"], "");
    assert!(
        text(&typo.stderr).contains("a similar argument exists: '--model'"),
        "{}",
        text(&typo.stderr)
    );
}

#[test]
fn a_prompt_argument_is_the_only_turn() {
    let out = run(&["hello world"], "ignored\n");
    assert!(out.status.success());
    assert_eq!(
        text(&out.stdout),
        "hello world\n",
        "the echo model answers; stdin is not read"
    );
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));

    let after_dashes = run(&["--", "ping"], "");
    assert_eq!(
        text(&after_dashes.stdout),
        "ping\n",
        "a command name after `--` is a prompt"
    );
}

#[test]
fn each_input_line_is_one_turn_until_exit() {
    let out = run(&[], "one\n\n  two  \r\nexit\nthree\n");
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), "one\ntwo\n");

    let out = run(&[], "last line without a newline");
    assert_eq!(text(&out.stdout), "last line without a newline\n");

    let out = run(&["-m", "echo"], "");
    assert!(out.status.success());
    assert!(out.stdout.is_empty(), "no input, no turn");
}

#[test]
fn the_environment_does_not_choose_the_model() {
    let out = harness()
        .env("HARNESS_MODEL", "anthropic:nope")
        .arg("still echo")
        .output()
        .expect("run harness");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "still echo\n");
}

/// Answers `count` requests on loopback with a two-byte body; the port and the thread.
fn server(count: usize) -> (u16, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let port = listener.local_addr().expect("address").port();
    let served = thread::spawn(move || {
        (0..count)
            .map(|_| {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).expect("request");
                    request.push(byte[0]);
                }
                let line = text(&request).lines().next().unwrap_or_default().to_owned();
                let body = if line.starts_with("HEAD") { "" } else { "ok" };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{body}"
                )
                .expect("response");
                line
            })
            .collect()
    });
    (port, served)
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn ping_reports_each_request_and_the_summary() {
    let (port, served) = server(2);
    let url = format!("http://127.0.0.1:{port}/probe");
    let out = run(&["ping", "-c", "2", "-i", "0", "-W", "10", &url], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let report = text(&out.stdout);
    assert!(
        report.starts_with(&format!("PING {url} (GET)\n")),
        "{report}"
    );
    assert_eq!(report.matches("status=200").count(), 2, "{report}");
    assert_eq!(report.matches("bytes=2").count(), 2, "{report}");
    assert!(
        report.contains("2 requests transmitted, 2 received, 0.0% loss"),
        "{report}"
    );
    assert!(report.contains("ttfb min/avg/max = "), "{report}");
    assert_eq!(served.join().expect("server"), ["GET /probe HTTP/1.1"; 2]);
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn ping_head_counts_no_body_and_a_dead_port_fails() {
    let (port, served) = server(1);
    let url = format!("127.0.0.1:{port}");
    // No scheme: https is assumed, so this one must be given one.
    let url = format!("http://{url}/");
    let out = run(&["ping", "-X", "head", "-c", "1", &url], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    let report = text(&out.stdout);
    assert!(
        report.contains("status=200") && !report.contains("bytes="),
        "{report}"
    );
    assert_eq!(served.join().expect("server"), ["HEAD / HTTP/1.1"]);

    // A port nobody listens on: every request fails, and the exit status says so.
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let dead = format!(
        "http://127.0.0.1:{}/",
        closed.local_addr().expect("address").port()
    );
    drop(closed);
    let out = run(&["ping", "-c", "2", "-i", "0", "-W", "5", &dead], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stdout).contains("0 received, 100.0% loss"),
        "{}",
        text(&out.stdout)
    );
    assert!(text(&out.stderr).contains("all requests failed"));
}

/// Waiting for input costs no thread: the process is its main thread and nothing else.
#[cfg(target_os = "linux")]
#[test]
fn an_idle_cli_has_no_thread_of_its_own() {
    let mut child = harness()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn harness");
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let threads = || {
        std::fs::read_dir(format!("/proc/{}/task", child.id()))
            .expect("task list")
            .count()
    };

    // One answered turn proves the process is up and waiting; then it is idle.
    stdin.write_all(b"ping\n").expect("write");
    let mut answer = [0; 5];
    stdout.read_exact(&mut answer).expect("answer");
    assert_eq!(&answer, b"ping\n");
    assert_eq!(threads(), 1, "idle: the main thread only");

    drop(stdin);
    assert!(child.wait().expect("exit").success());
}
