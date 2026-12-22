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

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Generous: Node starts slowly on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);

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

/// One `emulate` process, answering by its rules.
struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Server {
    fn start(name: &str, rules: &str) -> Self {
        Self::seeded(name, &format!(r#"{{"ai":{{"rules":[{rules}]}}}}"#))
    }

    /// With a whole seed file, YAML or the JSON that YAML includes.
    fn seeded(name: &str, seed: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::create_dir_all(&dir).expect("a directory");
        let file = dir.join("seed.yaml");
        std::fs::write(&file, seed).expect("the rules");
        // Free now, and very likely still when the server asks for it.
        let port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr());
        let port = port.expect("a port").port();
        let child = Command::new("emulate")
            .args(["start", "--service", "ai", "--port", &port.to_string()])
            .arg("--seed")
            .arg(&file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("emulate, from `mise run e2e`");
        let mut server = Self { child, port, dir };
        let end = Instant::now() + LIMIT;
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            let gone = server.child.try_wait().expect("its status");
            assert!(gone.is_none(), "emulate ended: {gone:?}");
            assert!(Instant::now() < end, "emulate does not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        server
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

    /// The binary (`HARNESS_BIN` names another build of it) with one provider.
    fn spawn(&self, format: &str, args: &[&str]) -> Child {
        let url = format!("http://127.0.0.1:{}", self.port);
        let mut cmd = Command::new(
            std::env::var_os("HARNESS_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_harness").into()),
        );
        // Nothing of the caller's: no keys, no proxies, no history file.
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("XDG_STATE_HOME", &self.dir)
            .current_dir(&self.dir)
            .args(args);
        if format == CLAUDE {
            cmd.env("ANTHROPIC_API_KEY", "k")
                .env("ANTHROPIC_BASE_URL", url);
        } else {
            cmd.env("OPENAI_API_KEY", "k")
                .env("OPENAI_BASE_URL", format!("{url}/v1"))
                .env("HARNESS_MODEL", "gpt-x");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the binary")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

        // What was said stays, and saying it twice would be worse than
        // stopping: no retry.
        let before = server.calls().len();
        let (status, out) = server.harness(format, &["cut"], "");
        assert_eq!(status, Some(1));
        let (text, error) = out.split_once('\n').expect("two lines");
        assert!(!text.is_empty() && "A reply that is cut off".starts_with(text.trim_end()));
        assert!(error.starts_with("error: "), "{out}");
        assert_eq!(server.calls().len() - before, 1);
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
            s.spawn(move || test(&Server::seeded(&format!("{name}-{format}"), PLAY), format));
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
