//! The real binary against servers this project did not write: `emulate`
//! speaks the Anthropic Messages and the `OpenAI` Responses APIs offline.
//! What the simulator's own fake could get wrong together with the codecs
//! shows here. Run by `mise run e2e`, which provides the server.
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "real processes in real time are what is tested"
)]

mod common;
#[path = "common/emulate.rs"]
mod emulate;
#[path = "common/pty.rs"]
mod pty;

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use emulate::Server;
use pty::Terminal;

/// A request as the server understood it.
#[derive(Debug, json::Decode)]
struct Call {
    format: String,
    model: String,
    stream: bool,
    store: bool,
    messages: Vec<Message>,
}

#[derive(Debug, json::Decode)]
struct Message {
    role: String,
    parts: Vec<Part>,
}

#[derive(Debug, json::Decode)]
struct Part {
    #[json(default)]
    text: String,
    #[json(default)]
    arguments: String,
    #[json(default)]
    output: String,
}

/// A directory of this binary's: another may be tested at the same time.
fn tmp(name: &str) -> PathBuf {
    let of = std::env::var_os("HARNESS_BIN").map_or(0, |bin| {
        let bytes = bin.as_encoded_bytes().iter();
        bytes.fold(0, |hash: u32, &b| {
            hash.wrapping_mul(31).wrapping_add(b.into())
        })
    });
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{of:x}"))
        .join(name)
}

/// How the tests talk to it.
impl Server {
    fn start(name: &str, rules: &str) -> Self {
        Self::seeded(tmp(name), &format!(r#"{{"ai":{{"rules":[{rules}]}}}}"#))
    }

    /// What it was asked so far.
    fn calls(&self) -> Vec<Call> {
        let mut conn = TcpStream::connect(("127.0.0.1", self.port)).expect("a connection");
        let get = "GET /_ai/calls HTTP/1.0\r\nHost: localhost\r\n\r\n";
        conn.write_all(get.as_bytes()).expect("a request");
        let mut answer = String::new();
        conn.read_to_string(&mut answer).expect("an answer");
        let (_, body) = answer.split_once("\r\n\r\n").expect("a body");
        json::decode(body).unwrap_or_else(|e| panic!("{e:?} in {body}"))
    }

    /// Run the binary on `stdin` with one provider: its status and output.
    fn harness(&self, format: &str, args: &[&str], stdin: &str) -> (Option<i32>, String) {
        let mut child = self.spawn(format, args);
        let mut input = child.stdin.take().expect("a pipe");
        input.write_all(stdin.as_bytes()).expect("its input");
        drop(input);
        let out = child.wait_with_output().expect("its end");
        let text = String::from_utf8(out.stdout).expect("UTF-8");
        (out.status.code(), text)
    }

    /// The binary with one provider, reading and writing pipes.
    fn spawn(&self, format: &str, args: &[&str]) -> Child {
        let mut cmd = self.command(format);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        cmd.spawn().expect("the binary")
    }

    fn command(&self, format: &str) -> Command {
        let mut cmd = Command::new(common::binary());
        // Nothing of the caller's: no keys, no proxies, no history file.
        cmd.env_clear()
            .envs(
                ["PATH", "LLVM_PROFILE_FILE"].map(|k| (k, std::env::var_os(k).unwrap_or_default())),
            )
            .env("XDG_STATE_HOME", &self.dir)
            // A hub in the same process, unless a test is about the other.
            .env("XDG_RUNTIME_DIR", "/dev/null")
            .env("TMPDIR", "/dev/null")
            .current_dir(&self.dir);
        self.serve(&mut cmd);
        if format != CLAUDE {
            cmd.env("HARNESS_MODEL", "gpt-x");
        }
        cmd
    }
}

const CLAUDE: &str = "anthropic-messages";
const FORMATS: [&str; 2] = [CLAUDE, "openai-responses"];

/// Each user message of a call, then each tool's output.
fn said(call: &Call) -> (Vec<&str>, Vec<&str>) {
    let of = |role: &'static str| {
        let messages = call.messages.iter().filter(move |m| m.role == role);
        messages.flat_map(|m| &m.parts)
    };
    (
        of("user").map(|p| p.text.as_str()).collect(),
        of("tool").map(|p| p.output.as_str()).collect(),
    )
}

#[test]
#[ignore = "needs emulate: mise run e2e"]
fn a_conversation_goes_back_whole() {
    let server = Server::start("conversation", "");
    for format in FORMATS {
        let before = server.calls().len();
        let out = server.harness(format, &[], "Grüße, 世界 🦀 \"x\\y\"\nand again\n");
        let want = "Grüße, 世界 🦀 \"x\\y\"\nand again\n";
        assert_eq!(out, (Some(0), want.into()), "{format}");
        let calls = &server.calls()[before..];
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert!(
                call.format == format && call.stream && !call.store,
                "{call:?}"
            );
        }
        let roles: Vec<&str> = calls[1].messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        let users = ["Grüße, 世界 🦀 \"x\\y\"", "and again"];
        assert_eq!(said(&calls[1]).0, users);
    }
    let models: Vec<String> = server.calls().into_iter().map(|c| c.model).collect();
    assert_eq!(
        models,
        ["claude-opus-5-6", "claude-opus-5-6", "gpt-x", "gpt-x"]
    );
}

/// Two calls at once, after some thinking: both commands really run, and
/// each result finds its call (the server refuses a call left without one).
#[test]
#[ignore = "needs emulate: mise run e2e"]
fn tools_run_for_real() {
    // The tool is named after the shell found; the rules take either.
    let rules = ["bash", "sh"].map(|shell| {
        format!(
            r#"{{"id":"{shell}","match":{{"tool":"{shell}","hasToolResult":false}},"reply":[
                {{"type":"reasoning","text":"Two commands."}},
                {{"type":"text","text":"Running."}},
                {{"type":"tool_call","name":"{shell}","arguments":{{"command":"echo one; exit 3"}}}},
                {{"type":"tool_call","name":"{shell}","arguments":{{"command":"printf 'tw\u006f'"}}}}]}}"#
        )
    });
    let last =
        r#"{"id":"last","match":{"hasToolResult":true},"reply":[{"type":"text","text":"Done."}]}"#;
    let server = Server::start("tools", &format!("{},{last}", rules.join(",")));
    for format in FORMATS {
        let before = server.calls().len();
        let out = server.harness(format, &["run", "them"], "");
        assert_eq!(out, (Some(0), "Running.\nDone.\n".into()), "{format}");
        let calls = &server.calls()[before..];
        let [_, second] = calls else {
            panic!("{calls:?}");
        };
        let (users, results) = said(second);
        assert_eq!(users, ["run them"]);
        assert_eq!(results, ["one\n[exit status: 3]", "two"], "{format}");
        let parts = second.messages.iter().flat_map(|m| &m.parts);
        assert_eq!(parts.filter(|p| !p.arguments.is_empty()).count(), 2);
    }
}

#[test]
#[ignore = "needs emulate: mise run e2e"]
fn failures_are_retried_or_told() {
    let rules = r#"
        {"id":"limit","match":{"textContains":"again","format":"anthropic-messages"},"times":1,
         "error":{"status":429,"message":"slow down","headers":{"retry-after":"1"}}},
        {"id":"busy","match":{"textContains":"again","format":"openai-responses"},"times":1,
         "error":{"status":503,"message":"busy"}},
        {"id":"no","match":{"textContains":"refuse"},"error":{"status":400,"message":"no such thing"}},
        {"id":"on","match":{"textContains":"connection broke"},
         "reply":[{"type":"text","text":"And its end."}]},
        {"id":"cut","match":{"textContains":"cut","stream":true},
         "reply":[{"type":"text","text":"A reply that is cut off long before its end."}],
         "fault":{"kind":"disconnect","afterChunks":1}}"#;
    let server = Server::start("failures", rules);
    for format in FORMATS {
        let before = server.calls().len();
        let out = server.harness(format, &["again"], "");
        assert_eq!(out, (Some(0), "again\n".into()), "{format}");
        assert_eq!(server.calls().len() - before, 2, "one retry");

        let (status, out) = server.harness(format, &["refuse"], "");
        assert_eq!(status, Some(1));
        assert!(
            out.contains("HTTP 400") && out.contains("no such thing"),
            "{out}"
        );

        // What was said stays, and the model goes on from there.
        let before = server.calls().len();
        let (status, out) = server.harness(format, &["cut"], "");
        assert_eq!(status, Some(0), "{out}");
        let (text, rest) = out.split_once('\n').expect("two lines");
        assert!(!text.is_empty() && "A reply that is cut off".starts_with(text.trim_end()));
        assert_eq!(rest, "And its end.\n");
        assert_eq!(server.calls().len() - before, 2);
    }
}

/// What `mise run play` answers with.
const PLAY: &str = include_str!("play.yaml");

/// The text a rule of [`PLAY`] ends with, as the server reads it.
fn block(rule: &str) -> String {
    let (_, rule) = PLAY.split_once(rule).expect("the rule");
    let (_, text) = rule.split_once("text: |-\n").expect("a block of text");
    let lines = text.lines().map_while(|l| match l.trim_start() {
        "" => Some(""),
        _ => l.strip_prefix("            "),
    });
    lines.collect::<Vec<_>>().join("\n").trim_end().to_owned()
}

/// Each format against a server of its own, both at once.
fn play(name: &str, test: impl Fn(&Server, &str) + Sync) {
    std::thread::scope(|s| {
        for format in FORMATS {
            let test = &test;
            s.spawn(move || {
                test(
                    &Server::seeded(tmp(&format!("{name}-{format}")), PLAY),
                    format,
                );
            });
        }
    });
}

/// Four rounds: calls side by side, one that fails, thinking in between. Each
/// request is the one before it with more at the end, or no cache would help.
#[test]
#[ignore = "needs emulate: mise run e2e"]
fn a_turn_takes_several_rounds() {
    play("rounds", |server, format| {
        std::fs::write(server.dir.join("README.md"), "# A project\n").expect("a file");
        let (status, out) = server.harness(format, &["summarize", "this", "repo"], "");
        let last = block("id: summary-4");
        let want = format!(
            "I'll start with the layout and the README.\nNow how big each part is.\n{last}\n"
        );
        assert_eq!((status, out), (Some(0), want), "{format}");

        let calls = server.calls();
        assert_eq!(calls.len(), 4, "{format}");
        let mut before = Vec::new();
        for call in &calls {
            let now: Vec<String> = call.messages.iter().map(|m| format!("{m:?}")).collect();
            assert!(now.len() > before.len() && now.starts_with(&before));
            before = now;
        }
        let (users, results) = said(&calls[3]);
        assert_eq!(users, ["summarize this repo"]);
        let [layout, readme, _, steps, missing] = results[..] else {
            panic!("{results:?}");
        };
        assert!(layout.contains("README.md"), "{layout}");
        assert_eq!(readme, "# A project\n");
        assert_eq!(steps, "step 1\nstep 2\nstep 3\n");
        assert!(missing.ends_with("[exit status: 1]"), "{missing}");
    });
}

/// A long reply shows as it is written, and all of it.
#[test]
#[ignore = "needs emulate: mise run e2e"]
fn a_long_answer_streams() {
    play("long", |server, format| {
        let mut child = server.spawn(format, &["what is the meaning of life?"]);
        let mut stdout = child.stdout.take().expect("a pipe");
        let (mut text, mut piece) = (Vec::new(), [0; 4096]);
        let (mut reads, start, mut first) = (0, Instant::now(), None);
        loop {
            let n = stdout.read(&mut piece).expect("its output");
            if n == 0 {
                break;
            }
            text.extend_from_slice(&piece[..n]);
            reads += 1;
            first.get_or_insert_with(|| start.elapsed());
        }
        let all = start.elapsed();
        assert!(child.wait().expect("its end").success());
        let text = String::from_utf8(text).expect("UTF-8");
        assert_eq!(text, format!("{}\n", block("id: life")), "{format}");
        let first = first.expect("some output");
        assert!(
            reads > 50 && first < all / 2,
            "{reads} reads, {first:?} of {all:?}"
        );
    });
}

/// A git index of 20,000 files in `dir`, for `@` to search.
fn work_tree(dir: &Path) {
    const NAMES: [&str; 12] = [
        "engine", "widget", "store", "route", "model", "parser", "queue", "token", "editor",
        "frame", "driver", "socket",
    ];
    let mut index = String::new();
    for n in 0..20_000usize {
        let [a, b, c] = [n % 12, n / 12 % 12, n * 7 % 12].map(|i| NAMES[i]);
        writeln!(index, "100644 {:040}\t{a}/{b}/{c}{n}.rs", 1).expect("a string");
    }
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::piped());
        let mut child = cmd.spawn().expect("git");
        let mut stdin = child.stdin.take().expect("a pipe");
        stdin.write_all(index.as_bytes()).ok(); // `init` does not read it
        drop(stdin);
        assert!(child.wait().expect("its end").success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["update-index", "--index-info"]);
}

impl Terminal {
    /// Type `keys` as a person does: one at a time, each one drawn before
    /// the next.
    fn keys(&mut self, keys: &str) {
        let mut rest = keys;
        while let Some(c) = rest.chars().next() {
            let end = match rest.strip_prefix("\x1b[") {
                Some(sequence) => {
                    let last = |c: char| c.is_ascii_alphabetic() || c == '~';
                    3 + sequence.find(last).expect("a whole sequence")
                }
                None => c.len_utf8(),
            };
            let (key, later) = rest.split_at(end);
            self.type_in(key.as_bytes());
            rest = later;
            let mut quiet = Duration::from_millis(20);
            while self.read(quiet).expect("a terminal") {
                quiet = Duration::from_millis(1);
            }
        }
    }

    /// The exit code, once it has written the last.
    fn end(mut self) -> Option<i32> {
        while self.read(pty::LIMIT).is_ok_and(|more| more) {}
        self.child.wait().expect("its end").code()
    }
}

/// A sitting at the terminal: typing, editing, a paste, `@` mentions,
/// history, resizes, long replies and tools with much output. `mise run
/// build` records what is hot from exactly this, so it also has to be what
/// people do most.
#[test]
#[ignore = "needs emulate: mise run e2e"]
fn a_session_at_the_terminal() {
    const LEFT: &str = "\x1b[D";
    const RIGHT: &str = "\x1b[C";
    const UP: &str = "\x1b[A";
    const DOWN: &str = "\x1b[B";
    const LOOP: &str = "i=0; while [ $i -lt 400 ]; do echo line $i of the output; i=$((i+1)); done";
    let line = "a reply is made of words, some short and some considerably longer; `code`, \
                **marks** and naïve “quotes” … 東京 на русском 🚀 C:/dir 3.14 {x: [1, 2]} ";
    let words = format!("{}THE END", format!("{}\\n", line.repeat(4)).repeat(120));
    let tools = ["bash", "sh"].map(|shell| {
        let call = format!(
            r#"{{"type":"tool_call","name":"{shell}","arguments":{{"command":"{LOOP}"}}}}"#
        );
        format!(
            r#"{{"id":"{shell}","match":{{"textContains":"run it","tool":"{shell}","hasToolResult":false}},
                "reply":[{{"type":"text","text":"Two at once."}},{call},{call}]}}"#
        )
    });
    let rules = format!(
        r#"{},{{"id":"words","reply":[{{"type":"reasoning","text":"{}"}},{{"type":"text","text":"{words}"}}]}}"#,
        tools.join(","),
        line.repeat(10),
    );
    std::thread::scope(|s| {
        for format in FORMATS {
            let rules = &rules;
            s.spawn(move || {
                let server = Server::start(&format!("session-{format}"), rules);
                work_tree(&server.dir);
                let mut t = Terminal::start(&mut server.command(format));
                t.wait("message");
                pty::set_size(&t.master, 100, 40);
                let ask = |t: &mut Terminal, text: &str| {
                    t.keys(text);
                    t.type_in(b"\r");
                    t.wait("THE END");
                    t.wait("\u{2500}\u{2500}");
                };

                t.keys(&"A question that wraps, with 東京 and some naïve words in it. ".repeat(6));
                t.keys(&format!("{}inserted here ", LEFT.repeat(40)));
                t.keys(&"\x7f".repeat(10));
                t.keys(&format!(
                    "{}{}",
                    [UP, DOWN].concat().repeat(5),
                    RIGHT.repeat(20)
                ));
                // Word left, delete a word, both ends, delete to the start.
                t.keys("\x1b[1;5D\x17\x01\x05\x15");
                t.type_in("\x1b[200~pasted naïve text\nover two lines\x1b[201~ ".as_bytes());
                t.keys("@");
                t.wait("driver/");
                t.keys(&format!(
                    "widpars{}store/token12{DOWN}\t ",
                    "\x7f".repeat(7)
                ));
                ask(&mut t, "what is this?");
                pty::set_size(&t.master, 70, 30);
                ask(&mut t, "run it");
                pty::set_size(&t.master, 120, 40);
                t.keys("\x12quest");
                t.keys("\x1b");
                // A lone Esc is one only after a pause.
                std::thread::sleep(Duration::from_millis(100));
                t.keys(&format!("\x15/he\t\x15{UP}{DOWN}\x15"));
                ask(&mut t, "and in the end?");
                t.type_in(b"\x03\x04");
                assert_eq!(t.end(), Some(0), "{format}");

                let calls = server.calls();
                let [first, _, _, last] = &calls[..] else {
                    panic!("{} calls", calls.len());
                };
                let (users, results) = said(last);
                let [question, "run it", "and in the end?"] = users[..] else {
                    panic!("{users:?}");
                };
                assert_eq!(said(first).0, [question]);
                assert!(
                    question.contains("pasted naïve text\nover two lines")
                        && question.contains("token")
                        && question.ends_with("what is this?"),
                    "{question:?}"
                );
                assert_eq!(results.len(), 2);
                for result in results {
                    assert!(result.contains("line 399 of the output"), "{result}");
                }

                let (status, out) = server.harness(format, &[], "tell me\nrun it\n");
                assert_eq!((status, out.matches("THE END").count()), (Some(0), 2));
            });
        }
    });
}

/// Terminals share one hub, a process of its own: what one leaves running
/// goes on there, another resumes it, and the hub leaves when it is not
/// needed any more.
#[test]
#[ignore = "needs emulate: mise run e2e"]
fn terminals_share_a_hub() {
    let tools = ["bash", "sh"].map(|shell| {
        let run = r#"{"command":"echo at $PWD with $MARK; ps -o comm=,args= -p $PPID; sleep 2; echo slept"}"#;
        format!(
            r#"{{"id":"{shell}","match":{{"tool":"{shell}","hasToolResult":false}},
                "reply":[{{"type":"tool_call","name":"{shell}","arguments":{run}}}]}}"#
        )
    });
    let end =
        r#"{"id":"end","match":{"hasToolResult":true},"reply":[{"type":"text","text":"THE END"}]}"#;
    let more = r#"{"id":"more","match":{"textContains":"say "},"reply":[{"type":"text","text":"THE END"}]}"#;
    let server = Server::start("hub", &format!("{more},{},{end}", tools.join(",")));
    // Short: a socket's path may have some hundred bytes.
    let runtime = std::env::temp_dir().join(format!("harness-e2e-{}", std::process::id()));
    std::fs::create_dir(&runtime).expect("a directory");
    let terminal = |mark: &str, place: &Path| {
        let mut cmd = server.command(CLAUDE);
        cmd.env("XDG_RUNTIME_DIR", &runtime)
            .env("TMPDIR", &runtime)
            .env("MARK", mark)
            .current_dir(place);
        let mut t = Terminal::start(&mut cmd);
        t.wait("message");
        t
    };

    // The hub starts in the first one's place; it is not the second's.
    let first = terminal("one", Path::new("/"));
    first.type_in(b"\x04");
    assert_eq!(first.end(), Some(0));
    let mut second = terminal("two", &server.dir);
    second.type_in(b"go\r");
    second.wait("with two");
    second.type_in(b"\x04");
    second.wait("background");
    second.type_in(b"\r");
    second.wait("still running in the background");
    assert_eq!(second.end(), Some(0));

    let mut third = terminal("three", &server.dir);
    third.type_in(b"/resume\r");
    third.wait("running in the background");
    third.type_in(b"\r");
    let shown = third.wait("THE END");
    let dir = server.dir.canonicalize().expect("its path");
    assert!(shown.contains("slept"), "{shown}");
    assert!(shown.contains(&*dir.to_string_lossy()), "{shown}");
    // `pkill harness`, also with `-f`, is not to mean the hub.
    #[cfg(target_os = "linux")]
    {
        let hub = shown.lines().find(|l| l.contains(" --hub"));
        let hub = hub.expect("what the hub is called");
        assert!(
            hub.contains("agent-hub") && !hub.contains("harness"),
            "{hub}"
        );
    }
    third.wait("\u{2500}\u{2500}");
    third.type_in(b"\x04");
    assert_eq!(third.end(), Some(0));
    assert_eq!(server.calls().len(), 2, "asked once, and with the result");

    // Not at once, but soon.
    // (Whatever it is called: `HARNESS_BIN` may speak another protocol.)
    let mut sockets = std::fs::read_dir(runtime.join("harness"))
        .expect("the hub's directory")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "sock"));
    let socket = sockets.next().expect("a hub, still there");
    assert_eq!(sockets.next(), None, "only one");
    let start = Instant::now();
    while socket.exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "it stays");
        std::thread::sleep(Duration::from_millis(50));
    }

    // The conversation is on disk: another hub goes on with it, also after
    // one that was killed.
    for (nth, mark) in ["four", "five"].into_iter().enumerate() {
        let mut next = terminal(mark, &server.dir);
        next.type_in(b"/resume\r");
        next.wait("just now");
        next.type_in(b"\r");
        let shown = next.wait("THE END");
        assert!(shown.contains("slept"), "{shown}");
        next.wait("\u{2500}\u{2500}");
        next.type_in(format!("say {mark}\r").as_bytes());
        // (What is shown of earlier turns ends the same.)
        next.wait(&format!("say {mark}"));
        next.wait("THE END");
        next.wait("\u{2500}\u{2500}");
        let calls = server.calls();
        assert_eq!(calls.len(), 3 + nth);
        let (users, results) = said(&calls[2 + nth]);
        assert_eq!(users, ["go", "say four", "say five"][..2 + nth]);
        assert!(results[0].contains("slept"));
        #[cfg(target_os = "linux")]
        {
            let hub = shown.lines().find(|l| l.contains(" --hub"));
            assert!(hub.is_some(), "what the command printed is shown");
            kill_hub(&runtime);
            next.wait("/resume in a new one");
            assert_eq!(next.end(), Some(1));
        }
        #[cfg(not(target_os = "linux"))]
        {
            next.type_in(b"\x04");
            assert_eq!(next.end(), Some(0));
        }
    }
    std::fs::remove_dir_all(&runtime).expect("nothing in use");
}

/// End the hub whose socket is in there, the hard way.
#[cfg(target_os = "linux")]
fn kill_hub(runtime: &Path) {
    let ours = format!("XDG_RUNTIME_DIR={}", runtime.display());
    let mut found = 0;
    for entry in std::fs::read_dir("/proc").expect("processes") {
        let dir = entry.expect("one").path();
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap_or_default();
        let has = |bytes: &[u8], want: &[u8]| bytes.split(|b| *b == 0).any(|b| b == want);
        if has(&read("cmdline"), b"--hub") && has(&read("environ"), ours.as_bytes()) {
            let pid = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.parse().ok());
            let pid = pid
                .and_then(rustix::process::Pid::from_raw)
                .expect("a number");
            rustix::process::kill_process(pid, rustix::process::Signal::KILL).expect("ours");
            found += 1;
        }
    }
    assert_eq!(found, 1, "the hub of this test");
}
