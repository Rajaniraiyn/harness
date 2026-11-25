//! The CLI end to end through its binary, in piped mode: arguments, the prompt-to-answer path
//! on the echo provider, `ping` against a loopback server, and the idle thread census.
//!
//! The model-driven paths run against a loopback server that replays canned streams and records
//! the requests; on Linux the interactive session (approval, Esc, queued prompts) runs on a pty.
//! The editor's keys and repaint are the terminal's own tests
//! plus `walking_skeleton` on a real console.

use std::{
    io::Write,
    process::{Command, Output, Stdio},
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

/// Waiting for input costs no thread: the process is its main thread and nothing else.
#[cfg(target_os = "linux")]
#[test]
fn an_idle_cli_has_no_thread_of_its_own() {
    use std::io::Read;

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

/// The tests that need the loopback server: its helpers are unused on the other targets.
#[cfg(any(windows, target_os = "linux"))]
mod loopback {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        process::{Output, Stdio},
        sync::mpsc,
        thread,
    };

    use super::{harness, run, text};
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

    /// One request the loopback model server received.
    #[derive(Debug)]
    struct Request {
        line: String,
        /// The head's header lines, lower-cased.
        headers: String,
        body: String,
    }

    impl Request {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        }

        fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("a JSON request body")
        }

        /// The messages of an OpenAI-shaped body.
        fn messages(&self) -> Vec<serde_json::Value> {
            self.json()["messages"]
                .as_array()
                .expect("messages")
                .clone()
        }
    }

    /// What the loopback model server answers one request with.
    enum Reply {
        /// 200 with a complete event stream.
        Sse(String),
        /// An error status with a JSON body.
        Error(u16, &'static str),
        /// 200 with `first`, then, once the test releases it, `rest`; with no `rest`, the
        /// response stays open until the client hangs up.
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only the pty tests split a reply")
        )]
        Split(String, Option<String>),
    }

    /// A loopback HTTP/1.1 server for a model API: one reply per request, in order.
    struct Model {
        port: u16,
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only the pty tests release a reply")
        )]
        release: mpsc::Sender<()>,
        served: thread::JoinHandle<Vec<Request>>,
    }

    impl Model {
        fn new(replies: Vec<Reply>) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
            let port = listener.local_addr().expect("address").port();
            let (release, released) = mpsc::channel();
            let served = thread::spawn(move || {
                replies
                    .into_iter()
                    .map(|reply| {
                        let (mut stream, _) = listener.accept().expect("accept");
                        let request = read_request(&mut stream);
                        respond(&mut stream, reply, &released);
                        request
                    })
                    .collect()
            });
            Self {
                port,
                release,
                served,
            }
        }

        /// `--base` for this server.
        fn base(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }

        /// Lets a [`Reply::Split`] send its rest.
        #[cfg_attr(
            not(target_os = "linux"),
            expect(dead_code, reason = "only the pty tests release a reply")
        )]
        fn release(&self) {
            self.release.send(()).expect("the server is up");
        }

        /// The requests, once every reply was served.
        fn requests(self) -> Vec<Request> {
            self.served.join().expect("server thread")
        }
    }

    fn read_request(stream: &mut TcpStream) -> Request {
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).expect("request head");
            head.push(byte[0]);
        }
        let head = text(&head).to_lowercase();
        let (line, headers) = head.split_once("\r\n").expect("a request line");
        let length = headers
            .lines()
            .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        stream.read_exact(&mut body).expect("request body");
        Request {
            line: line.to_owned(),
            headers: headers.to_owned(),
            body: String::from_utf8(body).expect("UTF-8 body"),
        }
    }

    fn respond(stream: &mut TcpStream, reply: Reply, released: &mpsc::Receiver<()>) {
        let open = |status: &str, kind: &str| {
            format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nConnection: close\r\n")
        };
        let sent = match reply {
            Reply::Sse(body) => write!(
                stream,
                "{}Content-Length: {}\r\n\r\n{body}",
                open("200 OK", "text/event-stream"),
                body.len()
            ),
            Reply::Error(status, body) => write!(
                stream,
                "{}Content-Length: {}\r\n\r\n{body}",
                open(&format!("{status} Error"), "application/json"),
                body.len()
            ),
            Reply::Split(first, rest) => {
                write!(stream, "{}\r\n{first}", open("200 OK", "text/event-stream"))
                    .and_then(|()| stream.flush())
                    .and_then(|()| match rest {
                        Some(rest) => {
                            released.recv().expect("released");
                            stream.write_all(rest.as_bytes())
                        }
                        // Waits for the client to hang up.
                        None => stream.read(&mut [0; 16]).map(drop),
                    })
            }
        };
        // A client that hung up early (a cancelled turn) is not the server's failure.
        drop(sent);
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/providers/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("a fixture")
    }

    /// The `data:` event of an `OpenAI` chunk with `delta` and `finish`.
    fn chunk(delta: &serde_json::Value, finish: Option<&str>) -> String {
        let body = serde_json::json!({"id": "c", "object": "chat.completion.chunk", "created": 1,
            "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
        format!("data: {body}\n\n")
    }

    /// An `OpenAI` stream that calls `tool` with `input`.
    fn openai_call(id: &str, tool: &str, input: &serde_json::Value) -> String {
        let call = serde_json::json!({"role": "assistant", "tool_calls": [{"index": 0, "id": id,
            "type": "function", "function": {"name": tool, "arguments": input.to_string()}}]});
        [
            chunk(&call, None),
            chunk(&serde_json::json!({}), Some("tool_calls")),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat()
    }

    /// An `OpenAI` stream that answers `text`.
    fn openai_answer(text: &str) -> String {
        [
            chunk(
                &serde_json::json!({"role": "assistant", "content": text}),
                None,
            ),
            chunk(&serde_json::json!({}), Some("stop")),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat()
    }

    /// An Anthropic stream that calls `tool` with `input`.
    fn anthropic_call(id: &str, tool: &str, input: &serde_json::Value) -> String {
        let event =
            |name: &str, data: serde_json::Value| format!("event: {name}\ndata: {data}\n\n");
        [
            event(
                "message_start",
                serde_json::json!({"type": "message_start", "message": {"id": "m", "type": "message",
                    "role": "assistant", "content": [], "model": "m", "stop_reason": null,
                    "usage": {"input_tokens": 1, "output_tokens": 1}}}),
            ),
            event(
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": id, "name": tool, "input": {}}}),
            ),
            event(
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
            ),
            event(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            event(
                "message_delta",
                serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 2}}),
            ),
            event("message_stop", serde_json::json!({"type": "message_stop"})),
        ]
        .concat()
    }

    /// The piped CLI on `model` against `server`, in `dir`, with `key` as its Anthropic key.
    fn ask(
        model: &str,
        server: &Model,
        key: Option<&str>,
        dir: &std::path::Path,
        stdin: &str,
    ) -> Output {
        let mut command = harness();
        command
            .args(["-m", model, "--base", &server.base()])
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(key) = key {
            let var = if model.starts_with("openai:") {
                "OPENAI_API_KEY"
            } else {
                "ANTHROPIC_API_KEY"
            };
            command.env(var, key);
        }
        let mut child = command.spawn().expect("spawn harness");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(stdin.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait for harness")
    }

    /// A fresh empty working directory.
    fn workdir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("harness-cli-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).expect("workdir");
        dir
    }

    /// What the text fixtures answer.
    const ANSWER: &str = "H\u{e9}llo \u{1f600}, \"world\"\n";

    /// The result the tool message answering `id` carries.
    fn tool_result(messages: &[serde_json::Value], id: &str) -> Option<String> {
        messages
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .map(|m| m["content"].as_str().expect("text").to_owned())
    }

    #[test]
    fn a_model_answer_streams_to_stdout() {
        let model = Model::new(vec![Reply::Sse(fixture("openai_text.sse"))]);
        let out = ask(
            "openai:gpt-test",
            &model,
            None,
            &workdir("text"),
            "hi there\n",
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), ANSWER);
        assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
        let requests = model.requests();
        assert_eq!(requests[0].line, "post /v1/chat/completions http/1.1");
        assert_eq!(
            requests[0].header("authorization"),
            None,
            "no key is sent when OPENAI_API_KEY is unset"
        );
        let body = requests[0].json();
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(
            requests[0].messages().last().expect("last")["content"],
            "hi there"
        );
        let tools: Vec<_> = body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|t| t["function"]["name"].as_str().expect("name"))
            .collect();
        assert_eq!(tools, ["shell", "read_file", "write_file", "list_dir"]);

        // A set key is sent, also to a loopback base.
        let model = Model::new(vec![Reply::Sse(fixture("openai_text.sse"))]);
        let out = ask(
            "openai:gpt-test",
            &model,
            Some("sk-x"),
            &workdir("text"),
            "hi\n",
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(
            model.requests()[0].header("authorization"),
            Some("bearer sk-x")
        );

        let model = Model::new(vec![Reply::Sse(fixture("anthropic_text.sse"))]);
        let out = ask(
            "anthropic:claude-test",
            &model,
            Some("k"),
            &workdir("text"),
            "hi\n",
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), ANSWER);
        assert_eq!(model.requests()[0].line, "post /v1/messages http/1.1");
    }

    #[test]
    fn file_tools_run_and_the_next_request_carries_their_results() {
        let dir = workdir("files");
        std::fs::write(dir.join("needle.txt"), "haystack contents").expect("file");
        let model = Model::new(vec![
            Reply::Sse(openai_call(
                "call_a",
                "list_dir",
                &serde_json::json!({"path": "."}),
            )),
            Reply::Sse(openai_call(
                "call_b",
                "read_file",
                &serde_json::json!({"path": "needle.txt"}),
            )),
            Reply::Sse(openai_answer("found it\n")),
        ]);
        let out = ask("openai:m", &model, None, &dir, "look around\n");
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(
            text(&out.stdout),
            "found it\n",
            "only the answer is on stdout"
        );
        // Calls that need no approval are shown when they start; the files tools stream no output.
        assert_eq!(
            text(&out.stderr),
            "list_dir {\"path\":\".\"}\nread_file {\"path\":\"needle.txt\"}\n"
        );

        let requests = model.requests();
        let second = requests[1].messages();
        assert!(
            tool_result(&second, "call_a")
                .expect("list_dir result")
                .contains("needle.txt")
        );
        let third = requests[2].messages();
        assert!(
            tool_result(&third, "call_a").is_some(),
            "the history is kept"
        );
        assert!(
            tool_result(&third, "call_b")
                .expect("read_file result")
                .contains("haystack contents")
        );
        drop(std::fs::remove_dir_all(dir));
    }

    #[test]
    fn a_shell_call_in_piped_mode_is_denied_and_the_model_is_told() {
        let model = Model::new(vec![
            Reply::Sse(openai_call(
                "call_s",
                "shell",
                &serde_json::json!({"argv": ["echo", "ran"]}),
            )),
            Reply::Sse(openai_answer("understood\n")),
        ]);
        let out = ask("openai:m", &model, None, &workdir("shell"), "run it\n");
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "understood\n");
        let log = text(&out.stderr);
        assert!(log.contains("denied: there is no terminal to ask"), "{log}");
        assert!(!log.contains("ran\n"), "the command did not run: {log}");
        let told = tool_result(&model.requests()[1].messages(), "call_s").expect("a tool message");
        assert!(told.contains("denied by the user"), "{told}");
    }

    #[test]
    fn an_api_error_ends_the_turn_with_status_one_and_never_shows_the_key() {
        let secret = "sk-ant-never-print-this";
        let model = Model::new(vec![Reply::Error(
            401,
            include_str!("fixtures/providers/anthropic_401.json"),
        )]);
        let out = ask(
            "anthropic:m",
            &model,
            Some(secret),
            &workdir("401"),
            "hello\n",
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
        let err = text(&out.stderr);
        assert!(
            err.contains("error: api error 401") && err.contains("invalid x-api-key"),
            "{err}"
        );
        assert!(!err.contains(secret));
        assert_eq!(model.requests()[0].header("x-api-key"), Some(secret));

        // The turn failed; the next line is still read and answered.
        let model = Model::new(vec![
            Reply::Error(401, include_str!("fixtures/providers/anthropic_401.json")),
            Reply::Sse(fixture("anthropic_text.sse")),
        ]);
        let out = ask(
            "anthropic:m",
            &model,
            Some(secret),
            &workdir("401"),
            "one\ntwo\n",
        );
        assert_eq!(out.status.code(), Some(1), "any failed turn fails the run");
        assert_eq!(text(&out.stdout), ANSWER);
        drop(model.requests());

        // No key at all: the lookup fails before any request is sent.
        let model = Model::new(vec![]);
        let out = ask("anthropic:m", &model, None, &workdir("nokey"), "hello\n");
        assert_eq!(out.status.code(), Some(1));
        assert!(
            text(&out.stderr).contains("credentials: variable not set"),
            "{}",
            text(&out.stderr)
        );
        assert!(model.requests().is_empty());
    }

    #[test]
    fn the_key_is_looked_up_for_every_request() {
        let model = Model::new(vec![
            Reply::Sse(fixture("anthropic_text.sse")),
            Reply::Sse(anthropic_call(
                "toolu_1",
                "list_dir",
                &serde_json::json!({"path": "."}),
            )),
            Reply::Sse(fixture("anthropic_text.sse")),
        ]);
        let out = ask(
            "anthropic:m",
            &model,
            Some("key-1"),
            &workdir("keys"),
            "first\nsecond\n",
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        let requests = model.requests();
        assert_eq!(
            requests.len(),
            3,
            "two turns, the second with a tool round trip"
        );
        for request in &requests {
            assert_eq!(
                request.header("x-api-key"),
                Some("key-1"),
                "{}",
                request.headers
            );
        }
        let messages = requests[2].json()["messages"]
            .as_array()
            .expect("messages")
            .len();
        assert_eq!(messages, 5, "user, answer, user, tool call, tool result");
    }

    /// The interactive session on a pty: approval, Esc and queued prompts.
    #[cfg(target_os = "linux")]
    mod pty {
        use std::os::fd::OwnedFd;

        use rustix::{
            event::{PollFd, PollFlags, Timespec, poll},
            fs::{Mode, OFlags, open},
            process::{Pid, PidfdFlags, pidfd_open},
            pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
            termios::{Winsize, tcsetwinsize},
        };

        use super::*;

        /// A hung child fails the test after this long.
        const WATCHDOG: Timespec = Timespec {
            tv_sec: 60,
            tv_nsec: 0,
        };

        struct Session {
            master: OwnedFd,
            seen: Vec<u8>,
            child: std::process::Child,
        }

        impl Session {
            fn open(model: &Model, dir: &std::path::Path) -> Self {
                Self::open_with(model, dir, &[])
            }

            /// Opens a session whose CLI also has `envs` in its environment.
            fn open_with(model: &Model, dir: &std::path::Path, envs: &[(&str, &str)]) -> Self {
                let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
                grantpt(&master).expect("grantpt");
                unlockpt(&master).expect("unlockpt");
                let path = ptsname(&master, Vec::new()).expect("ptsname");
                let slave =
                    open(path, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).expect("slave");
                let size = Winsize {
                    ws_row: 24,
                    ws_col: 100,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                tcsetwinsize(&slave, size).expect("tcsetwinsize");
                let dup = || Stdio::from(slave.try_clone().expect("dup"));
                let child = harness()
                    .args(["-m", "openai:m", "--base", &model.base()])
                    .env("TERM", "xterm-256color")
                    .envs(envs.iter().copied())
                    .current_dir(dir)
                    .stdin(dup())
                    .stdout(dup())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn harness");
                let mut session = Self {
                    master,
                    seen: Vec::new(),
                    child,
                };
                // Raw mode is set before this is written. Input sent earlier meets the
                // cooked tty, which turns the Enter's CR into LF, a newline in the draft.
                session.expect("[?2004h");
                session
            }

            fn send(&self, bytes: &[u8]) {
                assert_eq!(
                    rustix::io::write(&self.master, bytes),
                    Ok(bytes.len()),
                    "write"
                );
            }

            /// Waits until the child has printed `marker`, and forgets everything up to it.
            fn expect(&mut self, marker: &str) {
                loop {
                    let at = self
                        .seen
                        .windows(marker.len())
                        .position(|w| w == marker.as_bytes());
                    if let Some(at) = at {
                        self.seen.drain(..at + marker.len());
                        return;
                    }
                    let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
                    let ready = poll(&mut fds, Some(&WATCHDOG)).expect("poll");
                    let seen = String::from_utf8_lossy(&self.seen);
                    assert!(ready > 0, "timed out waiting for {marker:?}; saw {seen:?}");
                    let mut bytes = [0u8; 4096];
                    // EIO once the child is gone: what is left is all it printed.
                    let n = rustix::io::read(&self.master, &mut bytes).unwrap_or(0);
                    assert!(n > 0, "the child ended before {marker:?}; saw {seen:?}");
                    self.seen.extend_from_slice(&bytes[..n]);
                }
            }

            /// Ends the session the way a user does and checks the exit. A child that ignores
            /// it fails the test after the watchdog; the drop then kills and reaps it.
            fn exit(mut self) {
                self.send(b"exit\r");
                let pid = Pid::from_child(&self.child);
                let pidfd = pidfd_open(pid, PidfdFlags::empty()).expect("pidfd_open");
                // A pidfd becomes readable when its process has ended.
                let mut fds = [PollFd::new(&pidfd, PollFlags::IN)];
                let ready = poll(&mut fds, Some(&WATCHDOG)).expect("poll");
                assert!(ready > 0, "the child did not exit; saw {:?}", self.seen);
                let status = self.child.wait().expect("wait");
                assert!(status.success(), "{status}");
            }
        }

        impl Drop for Session {
            /// A session never outlives its test, whatever failed: the child is killed and
            /// reaped (already gone after [`exit`](Session::exit): both calls then do nothing).
            fn drop(&mut self) {
                drop(self.child.kill());
                drop(self.child.wait());
            }
        }

        fn shell_then_answer() -> Vec<Reply> {
            vec![
                Reply::Sse(openai_call(
                    "call_s",
                    "shell",
                    &serde_json::json!({"argv": ["echo", "from-shell"]}),
                )),
                Reply::Sse(openai_answer("finished\n")),
            ]
        }

        #[test]
        fn y_runs_the_asked_tool() {
            let model = Model::new(shell_then_answer());
            let mut session = Session::open(&model, &workdir("pty-y"));
            session.send(b"go\r");
            session.expect("allow shell");
            session.send(b"y");
            session.expect("allowed");
            session.expect("finished");
            session.exit();
            let told =
                tool_result(&model.requests()[1].messages(), "call_s").expect("a tool message");
            assert!(told.contains("from-shell"), "{told}");
        }

        #[test]
        fn the_shell_never_sees_the_provider_keys() {
            let script =
                "echo ANTHROPIC=${ANTHROPIC_API_KEY:+set} OPENAI=${OPENAI_API_KEY:+set} end";
            let model = Model::new(vec![
                Reply::Sse(openai_call(
                    "call_k",
                    "shell",
                    &serde_json::json!({"argv": ["sh", "-c", script]}),
                )),
                Reply::Sse(openai_answer("finished\n")),
            ]);
            let keys = [
                ("ANTHROPIC_API_KEY", "sk-ant-x"),
                ("OPENAI_API_KEY", "sk-x"),
            ];
            let mut session = Session::open_with(&model, &workdir("pty-keys"), &keys);
            session.send(b"go\r");
            session.expect("allow shell");
            session.send(b"y");
            session.expect("finished");
            session.exit();
            let told =
                tool_result(&model.requests()[1].messages(), "call_k").expect("a tool message");
            assert!(told.contains("ANTHROPIC= OPENAI= end"), "{told}");
        }

        #[test]
        fn n_denies_the_asked_tool() {
            let model = Model::new(shell_then_answer());
            let mut session = Session::open(&model, &workdir("pty-n"));
            session.send(b"go\r");
            session.expect("allow shell");
            session.send(b"n");
            session.expect("denied");
            session.expect("finished");
            session.exit();
            let told =
                tool_result(&model.requests()[1].messages(), "call_s").expect("a tool message");
            assert!(told.contains("denied by the user"), "{told}");
        }

        #[test]
        fn the_approval_shows_the_end_of_a_long_input() {
            let argv = ["echo".to_owned(), format!("{}TAILMARK", "x".repeat(300))];
            let model = Model::new(vec![
                Reply::Sse(openai_call(
                    "call_l",
                    "shell",
                    &serde_json::json!({ "argv": argv }),
                )),
                Reply::Sse(openai_answer("finished\n")),
            ]);
            let mut session = Session::open(&model, &workdir("pty-long"));
            session.send(b"go\r");
            session.expect("TAILMARK");
            session.send(b"n");
            session.expect("finished");
            session.exit();
            drop(model.requests());
        }

        #[test]
        fn esc_cancels_the_stream_and_drops_the_connection() {
            let first = chunk(
                &serde_json::json!({"role": "assistant", "content": "partial"}),
                None,
            );
            let model = Model::new(vec![Reply::Split(first, None)]);
            let mut session = Session::open(&model, &workdir("pty-esc"));
            session.send(b"talk\r");
            session.expect("partial");
            session.send(b"\x1b");
            session.expect("cancelled");
            session.exit();
            // The server returns only because the client closed the connection.
            assert_eq!(model.requests().len(), 1);
        }

        #[test]
        fn prompts_typed_during_a_turn_run_after_it_in_order() {
            let first = chunk(
                &serde_json::json!({"role": "assistant", "content": "one-"}),
                None,
            );
            let rest = [
                chunk(&serde_json::json!({"content": "done\n"}), None),
                chunk(&serde_json::json!({}), Some("stop")),
                "data: [DONE]\n\n".to_owned(),
            ]
            .concat();
            let model = Model::new(vec![
                Reply::Split(first, Some(rest)),
                Reply::Sse(openai_answer("two-done\n")),
            ]);
            let mut session = Session::open(&model, &workdir("pty-queue"));
            session.send(b"first\r");
            session.expect("one-");
            session.send(b"second\r");
            model.release();
            // The painter appends to the open "one-" line by cursor movement: "done" alone.
            session.expect("done");
            session.expect("> second");
            session.expect("two-done");
            session.exit();
            let requests = model.requests();
            let users: Vec<_> = requests[1]
                .messages()
                .iter()
                .filter(|m| m["role"] == "user")
                .map(|m| m["content"].clone())
                .collect();
            assert_eq!(users, ["first", "second"]);
        }
    }
}
