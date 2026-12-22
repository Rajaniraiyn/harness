//! End-to-end: `run` under `rt::sim` with a scripted terminal over a
//! `screen::Screen`, an in-memory filesystem and a scripted HTTP server.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Progress, Running, Tool};
use llm::testing::{self, Asked, Script};
use llm::{Provider, ToolResult};
use net::transport::{ChunkSender, Head, Prepared, Transport};
use net::{HeaderMap, NetError, StatusCode};
use os::{Size, TermEvent};
use rt::sim::Sim;

use crate::testing::{MemFs, ScriptTerm, Seen};
use crate::{Caps, Config, run};

const MS: Duration = Duration::from_millis(1);

/// What the server does with a request.
enum Answer {
    /// These events, one every 10 ms.
    Say(Script),
    /// This status and body.
    Status(u16, &'static str),
}

/// A server speaking both protocols. Without an answer left it says the
/// last message back, a word every 20 ms.
#[derive(Default)]
struct Server {
    answers: Mutex<VecDeque<Answer>>,
    asked: Mutex<Vec<(String, Asked)>>,
}

impl Server {
    fn with(answers: impl IntoIterator<Item = Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            asked: Mutex::default(),
        })
    }
}

impl Transport for Server {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let answer = |status, body: &str| {
            let status = StatusCode::from_u16(status).unwrap();
            tx.respond(Head::with_status(status, HeaderMap::new(), None));
            tx.push(body.as_bytes());
            tx.close();
        };
        let url = req.url.to_string();
        let claude = url.contains("claude.test");
        if url.contains("/models") {
            answer(
                200,
                if claude {
                    r#"{"data":[{"id":"claude-a","display_name":"Claude A","max_tokens":9}],"has_more":false}"#
                } else {
                    r#"{"object":"list","data":[{"id":"gpt-a","object":"model"}]}"#
                },
            );
            return Ok(());
        }
        let key = if claude { "x-api-key" } else { "authorization" };
        let key = req.headers.get(key).and_then(|v| v.to_str()).unwrap_or("");
        let body = std::str::from_utf8(req.body.as_deref().unwrap_or_default()).unwrap();
        let asked = testing::asked(body).unwrap();
        let echo = asked.users.last().cloned().unwrap_or_default();
        self.asked.lock().unwrap().push((key.to_owned(), asked));
        let (script, gap) = match self.answers.lock().unwrap().pop_front() {
            Some(Answer::Status(status, body)) => {
                answer(status, body);
                return Ok(());
            }
            Some(Answer::Say(script)) => (script, 10 * MS),
            None => {
                let words = echo.split_inclusive(char::is_whitespace);
                let text = words.map(str::to_owned).collect();
                (
                    Script {
                        text,
                        ..Script::default()
                    },
                    20 * MS,
                )
            }
        };
        let protocol = if claude { "anthropic" } else { "openai" };
        let events = testing::events(protocol, &script, &mut |s| json::encode(s));
        drop(rt::spawn(async move {
            tx.respond(Head::with_status(StatusCode::OK, HeaderMap::new(), None));
            for event in events {
                tx.push(testing::body(&[event]).as_bytes());
                rt::sleep(gap).await;
            }
            tx.close();
        }));
        Ok(())
    }
}

/// A tool that says `n` lines, one every 10 ms.
struct Count;

struct Counting(u64, u64, Option<rt::Sleep>);

impl Tool for Count {
    fn spec(&self) -> &llm::Tool {
        const SPEC: &llm::Tool = &llm::Tool {
            name: Cow::Borrowed("count"),
            description: Cow::Borrowed("Counts."),
            schema: Cow::Borrowed(r#"{"type":"object"}"#),
        };
        SPEC
    }

    fn start(&self, input: &str) -> Box<dyn Running + Send> {
        #[derive(json::Decode)]
        struct Input {
            to: u64,
        }
        let to = json::decode::<Input>(input).map_or(0, |i| i.to);
        Box::new(Counting(0, to, None))
    }

    fn title(&self, input: &str) -> String {
        format!("count {input}")
    }
}

impl Running for Counting {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        if self.0 == self.1 {
            return Poll::Ready(Progress::Done(if self.1 == 0 {
                ToolResult::error("nothing to count")
            } else {
                ToolResult::ok(format!("counted to {}", self.1))
            }));
        }
        let sleep = self.2.get_or_insert_with(|| rt::sleep(10 * MS));
        std::task::ready!(std::pin::Pin::new(sleep).poll(cx));
        self.2 = None;
        self.0 += 1;
        Poll::Ready(Progress::Output(format!("line {}\n", self.0)))
    }
}

fn client(server: &Arc<Server>) -> net::Client {
    net::Client::builder()
        .transport(Arc::clone(server) as Arc<dyn Transport>)
        .build()
        .unwrap()
}

/// One world: `term`, and the rest as the tests share it.
fn caps(term: ScriptTerm, fs: &Arc<MemFs>, server: &Arc<Server>) -> Caps {
    Caps {
        term: Box::new(term),
        fs: Arc::clone(fs) as Arc<dyn os::Fs>,
        env: env(),
        net: client(server),
        tools: vec![Box::new(Count)],
    }
}

/// Both providers, Claude first.
fn config() -> Config {
    let claude = Provider::new(&llm::Anthropic, "http://claude.test", "ck");
    let gpt = Provider::new(&llm::OpenAi, "http://gpt.test/v1", "gk");
    Config {
        providers: vec![Arc::new(claude), Arc::new(gpt)],
        ..Config::default()
    }
}

fn text(s: &str) -> Answer {
    Answer::Say(Script {
        text: vec![s.to_owned()],
        ..Script::default()
    })
}

fn calls(inputs: &[&str]) -> Answer {
    let call = |i: &&str| ("count".to_owned(), (*i).to_owned());
    Answer::Say(Script {
        text: vec!["Let me count.".into()],
        calls: inputs.iter().map(call).collect(),
        ..Script::default()
    })
}

fn env() -> os::Env {
    os::Env {
        cwd: PathBuf::from("/w"),
        term: Some("xterm-256color".into()),
        state_dir: Some(PathBuf::from("/state/harness")),
        no_color: None,
    }
}

struct Ran {
    status: u8,
    seen: Arc<Mutex<Seen>>,
    fs: Arc<MemFs>,
}

impl Ran {
    fn lines(&self) -> Vec<String> {
        self.seen.lock().unwrap().screen.transcript()
    }

    fn has(&self, want: &str) -> bool {
        self.lines().iter().any(|l| l.contains(want))
    }

    fn line_index(&self, want: &str) -> usize {
        self.lines()
            .iter()
            .position(|l| l.contains(want))
            .unwrap_or_else(|| panic!("{want:?} not on screen:\n{}", self.lines().join("\n")))
    }
}

fn session(
    seed: u64,
    term: ScriptTerm,
    fs: Arc<MemFs>,
    server: &Arc<Server>,
    config: Config,
) -> Ran {
    let record = term.seen();
    let caps = caps(term, &fs, server);
    let sim = Sim::new(seed).time_limit(Duration::from_secs(3600));
    let status = sim.block_on(run(caps, config)).unwrap();
    assert!(sim.panicked().is_empty(), "a task panicked");
    Ran {
        status,
        seen: record,
        fs,
    }
}

#[test]
fn a_reply_streams_above_the_prompt() {
    for seed in 0..8 {
        let term = ScriptTerm::new(60, 12)
            .typed(5 * MS, "hello big world")
            .bytes(5 * MS, b"\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let fs = Arc::new(MemFs::new());
        let r = session(seed, term, Arc::clone(&fs), &Arc::default(), config());
        assert_eq!(r.status, 0);
        let banner = r.line_index("harness \u{b7} anthropic/claude-opus-5-6");
        let input = r.line_index("> hello big world");
        let reply = r
            .lines()
            .iter()
            .rposition(|l| l == "hello big world")
            .expect("reply line");
        assert!(banner < input && input < reply, "{:?}", r.lines());
        let hist = r.fs.get("/state/harness/history").expect("history saved");
        assert!(String::from_utf8_lossy(&hist).contains("hello big world"));
        let s = r.seen.lock().unwrap();
        assert!(!s.raw, "raw mode left");
        assert!(
            s.bytes.ends_with(s.modes.restore),
            "restore bytes written last"
        );
        assert!(s.screen.marks().len() >= 2, "OSC 133 marks");
    }
}

/// A serial line or a pty nobody sized reports 0×0: the session still paints.
#[test]
fn an_unknown_size_is_80_by_24() {
    let term = ScriptTerm::sizeless()
        .typed(5 * MS, "hi there")
        .bytes(5 * MS, b"\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(3, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert_eq!(r.status, 0);
    assert!(r.has("> hi there"), "{:?}", r.lines());
}

#[test]
fn history_is_recalled_from_the_state_dir() {
    let fs = Arc::new(MemFs::new());
    let mut h = edit::History::new();
    h.push("from last time");
    fs.insert("/state/harness/history", h.to_bytes());
    let term = ScriptTerm::new(60, 10)
        .bytes(5 * MS, b"\x1b[A")
        .bytes(5 * MS, b"\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(1, term, fs, &Arc::default(), config());
    assert!(
        r.lines().iter().any(|l| l == "from last time"),
        "{:?}",
        r.lines()
    );
}

#[test]
fn first_message_and_typing_during_the_reply() {
    let long = "one two three four five six seven eight nine ten";
    let term = ScriptTerm::new(50, 10)
        .typed(3 * MS, "abc")
        .bytes(Duration::from_secs(2), b"\x04");
    let config = Config {
        first_message: Some(long.into()),
        ..config()
    };
    let r = session(3, term, Arc::new(MemFs::new()), &Arc::default(), config);
    let echo = r.line_index(&format!("> {long}"));
    let reply = r.lines().iter().rposition(|l| l == long).expect("reply");
    assert!(echo < reply);
    // What was typed while streaming is still in the input (Ctrl+D on a
    // non-empty line deletes forward, it does not exit) — the session ended
    // at the close of input instead.
    assert!(r.has("> abc"), "{:?}", r.lines());
}

#[test]
fn escape_cancels_the_reply() {
    let long = "a b c d e f g h i j k l m n o p q r s t u v w x y z";
    let term = ScriptTerm::new(60, 10)
        .typed(MS, long)
        .bytes(MS, b"\r")
        .bytes(50 * MS, b"\x1b")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(4, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert!(r.has("cancelled"), "{:?}", r.lines());
    assert!(
        !r.lines().iter().any(|l| l == long),
        "the whole reply never came"
    );
}

#[test]
fn commands_run_and_unknown_ones_say_so() {
    let term = ScriptTerm::new(70, 16)
        .typed(MS, "/help\r")
        .typed(MS, "/model x")
        .bytes(50 * MS, b"\r")
        .typed(MS, "/nope\r")
        .typed(MS, "/exit\r");
    let r = session(5, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert_eq!(r.status, 0);
    assert!(r.has("/model [id]"), "{:?}", r.lines());
    assert!(r.has("model: anthropic/x"));
    assert!(r.has("unknown command /nope"));
}

#[test]
fn slash_menu_completes_a_command() {
    // "/he" + Tab → "/help", Enter submits it.
    let term = ScriptTerm::new(70, 16)
        .typed(MS, "/he")
        .bytes(MS, b"\t")
        .bytes(MS, b"\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(6, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert!(r.has("show commands and keys"), "{:?}", r.lines());
}

fn repo() -> Arc<MemFs> {
    let fs = Arc::new(MemFs::new());
    fs.insert(
        "/w/.git/index",
        find::testing::index(&["README.md", "src/main.rs", "src/lib.rs"]),
    );
    fs
}

#[test]
fn mention_attaches_a_file_token() {
    for seed in 0..4 {
        let term = ScriptTerm::new(60, 14)
            .typed(2 * MS, "see @mai")
            .bytes(20 * MS, b"\r") // attach (menu open: does not submit)
            .bytes(5 * MS, b"\r") // submit
            .bytes(Duration::from_secs(1), b"\x04");
        let r = session(seed, term, repo(), &Arc::default(), config());
        // The finished input shows the token label, the reply the full path.
        assert!(r.has("> see @main.rs"), "{:?}", r.lines());
        assert!(
            r.lines().iter().any(|l| l == "see @src/main.rs"),
            "{:?}",
            r.lines()
        );
    }
}

#[test]
fn tab_descends_into_a_folder() {
    let term = ScriptTerm::new(60, 14)
        .typed(2 * MS, "@sr")
        .bytes(20 * MS, b"\t") // "@src/" (folder ranks first), query stays open
        .typed(5 * MS, "lib")
        .bytes(20 * MS, b"\r") // attach src/lib.rs
        .bytes(5 * MS, b"\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(7, term, repo(), &Arc::default(), config());
    assert!(
        r.lines().iter().any(|l| l == "@src/lib.rs"),
        "{:?}",
        r.lines()
    );
}

#[test]
fn resize_and_suspend_keep_the_session_alive() {
    let term = ScriptTerm::new(40, 10)
        .typed(MS, "some text that is long enough to wrap the row")
        .then(MS, TermEvent::Resize(Size { cols: 20, rows: 6 }))
        .bytes(MS, b"\x1a") // Ctrl+Z
        .then(MS, TermEvent::Resize(Size { cols: 50, rows: 12 }))
        .bytes(MS, b"\r")
        .bytes(Duration::from_secs(2), b"\x04");
    let r = session(8, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert_eq!(r.status, 0);
    assert_eq!(r.seen.lock().unwrap().suspends, 1);
    assert!(r.has("long enough"), "{:?}", r.lines());
}

#[test]
fn without_job_control_ctrl_z_ends_the_input() {
    let mut term = ScriptTerm::new(40, 10)
        .typed(MS, "kept")
        .bytes(MS, b"\x1a") // Not on an empty line: nothing happens.
        .bytes(MS, b"\x15\x1a")
        .typed(MS, "never read");
    term.job_control = false;
    let r = session(8, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert_eq!((r.status, r.seen.lock().unwrap().suspends), (0, 0));
    assert!(!r.has("never read"), "{:?}", r.lines());
}

#[test]
fn both_providers_keep_one_conversation() {
    for seed in 0..4 {
        let server = Server::with([text("Hello there"), text("Hello again")]);
        let term = ScriptTerm::new(60, 12)
            .typed(MS, "hi\r")
            .typed(Duration::from_secs(1), "/model gpt-9")
            .bytes(50 * MS, b"\r")
            .typed(MS, "again\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let r = session(seed, term, Arc::default(), &server, config());
        assert_eq!(r.status, 0);
        assert!(r.line_index("Hello there") < r.line_index("model: openai/gpt-9"));
        assert!(r.has("Hello again"), "{:?}", r.lines());
        assert!(r.has("42 in (30 cached), 7 out"), "{:?}", r.lines());
        let asked = server.asked.lock().unwrap();
        let [(key, first), (other, second)] = &asked[..] else {
            panic!("{asked:?}");
        };
        assert_eq!((key.as_str(), other.as_str()), ("ck", "Bearer gk"));
        assert_eq!(
            (&*first.model, &*second.model),
            ("claude-opus-5-6", "gpt-9")
        );
        assert!(first.stream && second.stream);
        assert_eq!(first.users, ["hi"]);
        assert_eq!(second.users, ["hi", "again"]);
    }
}

#[test]
fn errors_are_shown_and_passing_ones_retried() {
    let server = Server::with([
        Answer::Status(529, r#"{"error":{"message":"busy"}}"#),
        text("made it"),
        Answer::Status(401, r#"{"error":{"message":"bad key"}}"#),
    ]);
    let term = ScriptTerm::new(60, 12)
        .typed(MS, "hi\r")
        .typed(Duration::from_secs(2), "again\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(9, term, Arc::default(), &server, config());
    let busy = r.line_index("HTTP 529: busy; trying again in 0.5 s");
    assert!(busy < r.line_index("made it"));
    assert!(r.has("error: HTTP 401: bad key"), "{:?}", r.lines());
}

#[test]
fn tools_run_and_the_model_goes_on() {
    for (seed, model) in [(1, "claude-a"), (2, "gpt-a")] {
        let server = Server::with([calls(&[r#"{"to":14}"#, "{}", r#"{"to":2}"#]), text("Done.")]);
        let term = ScriptTerm::new(60, 60)
            .typed(MS, "count\r")
            .bytes(Duration::from_secs(2), b"\x04");
        let config = Config {
            model: Some(model.into()),
            ..config()
        };
        let r = session(seed, term, Arc::default(), &server, config);
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        let want = ["counted to 14", "nothing to count", "counted to 2"];
        assert_eq!(asked[1].1.results, want);
        // One tool after the other, each cut to its start and its last line.
        let lines = r.lines();
        let from = r.line_index("Let me count.");
        let to = r.line_index("Done.");
        let shown: Vec<&str> = lines[from..to].iter().map(String::as_str).collect();
        let mut want: Vec<String> = vec!["Let me count.".into(), String::new()];
        want.push("count {\"to\":14}".into());
        want.extend((1..=10).map(|n| format!("  line {n}")));
        want.extend(["  \u{2026} 3 more lines", "  line 14", ""].map(Into::into));
        want.extend(["count {}", "  nothing to count", ""].map(Into::into));
        want.extend(["count {\"to\":2}", "  line 1", "  line 2", ""].map(Into::into));
        assert_eq!(shown, want);
    }
}

#[test]
fn a_cancelled_tool_leaves_a_conversation_that_goes_on() {
    let server = Server::with([calls(&[r#"{"to":99}"#]), text("Fine.")]);
    let term = ScriptTerm::new(60, 40)
        .typed(MS, "count\r")
        .bytes(300 * MS, b"\x1b")
        .typed(200 * MS, "stop\r")
        .bytes(Duration::from_secs(2), b"\x04");
    let r = session(5, term, Arc::default(), &server, config());
    let cancelled = r.line_index("cancelled");
    assert!(r.line_index("line 3") < cancelled && cancelled < r.line_index("Fine."));
    let asked = server.asked.lock().unwrap();
    assert_eq!(asked[1].1.users, ["count", "stop"]);
}

#[test]
fn models_are_listed_and_completed() {
    let term = ScriptTerm::new(60, 20)
        .typed(MS, "/model\r")
        .typed(100 * MS, "/model gpt")
        .bytes(50 * MS, b"\r") // accept the only match
        .bytes(MS, b"\r")
        .bytes(100 * MS, b"\x04");
    let r = session(6, term, Arc::default(), &Arc::default(), config());
    assert!(r.has("  anthropic/claude-a  Claude A"), "{:?}", r.lines());
    assert!(r.has("  openai/gpt-a"));
    assert!(r.has("model: openai/gpt-a"), "{:?}", r.lines());
}

#[test]
fn effort_is_set_and_goes_with_the_model() {
    let server = Server::with(["a", "b", "c", "d"].map(text));
    let term = ScriptTerm::new(70, 40)
        .typed(MS, "/effort hi\t\r") // the first match
        .typed(MS, "one\r")
        .typed(Duration::from_secs(1), "/model gpt-9\r")
        .typed(MS, "two\r")
        .typed(Duration::from_secs(1), "/model gpt-4o\r")
        .typed(MS, "three\r")
        .typed(Duration::from_secs(1), "/effort odd\r")
        .typed(MS, "/effort\r")
        .typed(MS, "four\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(11, term, Arc::default(), &server, config());
    let high = "model: anthropic/claude-opus-5-6 \u{b7} high effort";
    assert!(r.has(high), "{:?}", r.lines());
    assert!(r.has("effort: odd"));
    let asked = server.asked.lock().unwrap();
    let efforts: Vec<_> = asked.iter().map(|a| a.1.effort.as_deref()).collect();
    assert_eq!(efforts, [Some("high"), Some("high"), None, Some("odd")]);
}

/// Up from a found line goes by its own text, not by the tokens of the
/// draft it replaced.
#[test]
fn a_found_line_is_laid_out_as_itself() {
    let term = ScriptTerm::new(60, 12)
        .typed(MS, "abcdefghijklmnop\\\rabcdefghijklm\r")
        .typed(Duration::from_secs(1), "@mai")
        .bytes(20 * MS, b"\r")
        .bytes(MS, b"\x12op")
        .bytes(MS, b"\x1b[AX\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let server = Arc::<Server>::default();
    session(12, term, repo(), &server, config());
    let asked = server.asked.lock().unwrap();
    let last = asked.last().unwrap().1.users.last().unwrap();
    assert_eq!(last, "abcdefghijklmXnop\nabcdefghijklm");
}

/// Run a session on pipes: the status and what was written.
fn piped(term: ScriptTerm, server: &Arc<Server>, config: Config) -> (u8, String) {
    let r = session(10, term, Arc::default(), server, config);
    let bytes = r.seen.lock().unwrap().bytes.clone();
    (r.status, String::from_utf8(bytes).unwrap())
}

#[test]
fn piped_lines_get_plain_replies() {
    let term = ScriptTerm::piped()
        .bytes(MS, b"one two\r\n")
        .bytes(MS, b"\n  \nthree")
        .bytes(MS, b"\x1b[31m\n");
    let out = piped(term, &Arc::default(), config());
    assert_eq!(out, (0, "one two\nthree[31m\n".into()));
    // Tools run; the reply is what was said around them.
    let server = Server::with([calls(&[r#"{"to":2}"#]), text("Two.\n")]);
    let out = piped(ScriptTerm::piped().bytes(MS, b"count"), &server, config());
    assert_eq!(out, (0, "Let me count.\nTwo.\n".into()));
}

#[test]
fn piped_first_message_only() {
    let term = ScriptTerm::piped().bytes(MS, b"never read\n");
    let config = Config {
        first_message: Some(" hi there ".into()),
        ..config()
    };
    assert_eq!(
        piped(term, &Arc::default(), config),
        (0, "hi there\n".into())
    );
}

#[test]
fn piped_exit_and_failures() {
    let term = ScriptTerm::piped().bytes(MS, b"/nope\n/exit\nnot answered\n");
    let out = piped(term, &Arc::default(), config());
    assert_eq!(
        out,
        (1, "error: unknown command /nope (try /help)\n".into())
    );
    let server = Server::with([Answer::Status(400, "no")]);
    let out = piped(ScriptTerm::piped().bytes(MS, b"x"), &server, config());
    assert_eq!(out, (1, "error: HTTP 400: no\n".into()));
    // OpenAI has no default model: it has to be named.
    let config = Config {
        providers: config().providers.split_off(1),
        ..Config::default()
    };
    let (status, out) = piped(ScriptTerm::piped().bytes(MS, b"x"), &Arc::default(), config);
    assert!(status == 1 && out.starts_with("error: no model"), "{out}");
}

#[test]
fn a_message_queued_during_a_reply_never_splits_it() {
    let long = "a b c d e f g h i j k l m n o p";
    let term = ScriptTerm::new(70, 12)
        .typed(MS, long)
        .bytes(MS, b"\r")
        .bytes(60 * MS, b"next\r")
        .bytes(Duration::from_secs(2), b"\x04");
    let r = session(13, term, Arc::new(MemFs::new()), &Arc::default(), config());
    let lines = r.lines();
    let reply = lines
        .iter()
        .position(|l| l == long)
        .expect("whole reply line");
    let echoed = r.line_index("> next");
    assert!(reply < echoed, "{lines:?}");
    assert!(lines.iter().any(|l| l == "next"), "{lines:?}");
    assert!(!r.has("queued"), "{lines:?}");
}
