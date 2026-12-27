//! End-to-end: `run` under `rt::sim` with a scripted terminal over a
//! `screen::Screen`, an in-memory filesystem and a scripted HTTP server.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Agent, Progress, Running, Tool};
use llm::testing::{self, Asked, Script};
use llm::{Provider, ToolResult};
use net::transport::{ChunkSender, Head, Prepared, Transport};
use net::{HeaderMap, NetError, StatusCode};
use os::{Size, TermEvent};
use rt::sim::Sim;

use crate::testing::{MemFs, ScriptTerm, Seen};
use crate::{Caps, run};
use hub::testing::{Sockets, Trouble, Troubles};
use hub::{Config, Hub, Keep, Setup};
use store::Store;
use store::testing::{Memory, Op};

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
    /// It does not say what models it has.
    secretive: bool,
    /// How much Claude reads, if it says.
    window: u64,
    /// How often it was asked for them.
    listed: AtomicUsize,
    /// Sizes of the compressed requests, which it refuses.
    packed: Mutex<Vec<usize>>,
    /// What goes wrong with its sockets, and those.
    troubles: Mutex<Option<Troubles>>,
    sockets: Mutex<Option<Arc<Sockets<Self>>>>,
}

impl Server {
    fn with(answers: impl IntoIterator<Item = Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            ..Self::default()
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
            self.listed.fetch_add(1, Ordering::Relaxed);
            if self.secretive {
                answer(403, "no");
                return Ok(());
            }
            let claude = claude.then(|| {
                format!(
                    r#"{{"data":[{{"id":"claude-a","display_name":"Claude A","max_tokens":9,"max_input_tokens":{}}}],"has_more":false}}"#,
                    self.window
                )
            });
            let gpt = r#"{"object":"list","data":[{"id":"gpt-a","object":"model"}]}"#;
            answer(200, claude.as_deref().unwrap_or(gpt));
            return Ok(());
        }
        let key = if claude { "x-api-key" } else { "authorization" };
        let key = req.headers.get(key).and_then(|v| v.to_str()).unwrap_or("");
        if req.headers.get("content-encoding").is_some() {
            let size = req.body.as_deref().map_or(0, <[u8]>::len);
            self.packed.lock().unwrap().push(size);
            answer(415, "no");
            return Ok(());
        }
        let body = std::str::from_utf8(req.body.as_deref().unwrap_or_default()).unwrap();
        let asked = testing::asked(body).unwrap();
        let echo = asked.users.last().cloned().unwrap_or_default();
        let warm = asked.warm;
        self.asked.lock().unwrap().push((key.to_owned(), asked));
        if warm {
            let protocol = if claude { "anthropic" } else { "openai" };
            answer(200, &testing::warmed(protocol, 120_000));
            return Ok(());
        }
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

/// A tool that says `n` lines, one every 10 ms. After one of them it has news
/// three seconds later.
#[derive(Default)]
struct Count(Mutex<Option<rt::Sleep>>);

struct Counting(u64, u64, Option<rt::Sleep>);

/// A tool that does what it is told: it prints this, takes so long, and may
/// fail.
struct Say;

#[derive(json::Decode)]
struct Saying {
    title: String,
    output: String,
    seconds: u64,
    fails: bool,
}

struct Said(Option<Saying>, Option<rt::Sleep>);

impl Tool for Say {
    fn spec(&self) -> &llm::Tool {
        const SPEC: &llm::Tool = &llm::Tool {
            name: Cow::Borrowed("say"),
            description: Cow::Borrowed("Says."),
            schema: Cow::Borrowed(r#"{"type":"object"}"#),
        };
        SPEC
    }

    fn start(&self, input: &str, _: &Agent) -> Box<dyn Running + Send> {
        Box::new(Said(json::decode(input).ok(), None))
    }

    fn title(&self, input: &str) -> String {
        json::decode::<Saying>(input).map_or_else(|_| String::new(), |i| i.title)
    }
}

impl Running for Said {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        let saying = self.0.as_mut().expect("good input");
        if !saying.output.is_empty() {
            return Poll::Ready(Progress::Output(std::mem::take(&mut saying.output)));
        }
        let over = rt::sleep(Duration::from_secs(saying.seconds));
        std::task::ready!(std::pin::Pin::new(self.1.get_or_insert(over)).poll(cx));
        let result = if saying.fails {
            ToolResult::error("it failed")
        } else {
            ToolResult::ok("fine")
        };
        Poll::Ready(Progress::Done(result, String::new()))
    }
}

impl Tool for Count {
    fn spec(&self) -> &llm::Tool {
        const SPEC: &llm::Tool = &llm::Tool {
            name: Cow::Borrowed("count"),
            description: Cow::Borrowed("Counts."),
            schema: Cow::Borrowed(r#"{"type":"object"}"#),
        };
        SPEC
    }

    fn start(&self, input: &str, _: &Agent) -> Box<dyn Running + Send> {
        #[derive(json::Decode)]
        struct Input {
            to: u64,
        }
        let to = json::decode::<Input>(input).map_or(0, |i| i.to);
        if to == 1 {
            *self.0.lock().unwrap() = Some(rt::sleep(Duration::from_secs(3)));
        }
        Box::new(Counting(0, to, None))
    }

    fn title(&self, input: &str) -> String {
        format!("count {input}")
    }

    fn poll_news(&self, cx: &mut Context<'_>) -> Poll<String> {
        let mut late = self.0.lock().unwrap();
        let Some(sleep) = &mut *late else {
            return Poll::Pending;
        };
        std::task::ready!(std::pin::Pin::new(sleep).poll(cx));
        *late = None;
        Poll::Ready("one is over\nand done".to_owned())
    }
}

impl Running for Counting {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        if self.0 == self.1 {
            let result = if self.1 == 0 {
                ToolResult::error("nothing to count")
            } else {
                ToolResult::ok(format!("counted to {}", self.1))
            };
            return Poll::Ready(Progress::Done(result, String::new()));
        }
        let sleep = self.2.get_or_insert_with(|| rt::sleep(10 * MS));
        std::task::ready!(std::pin::Pin::new(sleep).poll(cx));
        self.2 = None;
        self.0 += 1;
        Poll::Ready(Progress::Output(format!("line {}\n", self.0)))
    }
}

fn client(server: &Arc<Server>) -> net::Client {
    let troubles = server.troubles.lock().unwrap().take();
    let troubles = troubles.unwrap_or_else(|| Box::new(|_| None));
    let sockets = Arc::new(Sockets::new(Arc::clone(server), troubles));
    *server.sockets.lock().unwrap() = Some(Arc::clone(&sockets));
    net::Client::builder().transport(sockets).build().unwrap()
}

/// A hub whose sessions get `config`.
fn hub(server: &Arc<Server>, config: Config, background: bool) -> Hub {
    hub_on(&Arc::default(), None, server, config, background)
}

fn hub_on(
    fs: &Arc<MemFs>,
    keep: Option<Keep>,
    server: &Arc<Server>,
    config: Config,
    background: bool,
) -> Hub {
    let prepare = move |_: Arc<proto::Open>| {
        Ok(Setup {
            config: config.clone(),
            tools: vec![Box::new(Count::default()), Box::new(Say)],
        })
    };
    let fs = Arc::clone(fs) as Arc<dyn os::Fs>;
    Hub::new(client(server), fs, background, keep, Box::new(prepare))
}

/// A front end of `hub` at `term`.
fn caps(term: ScriptTerm, hub: &Hub) -> Caps {
    let (ours, theirs) = proto::pipe();
    hub.attach(Box::new(theirs));
    Caps {
        term: Box::new(term),
        env: env(),
        hub: Box::new(ours),
        open: proto::Open {
            cwd: "/w".into(),
            env: Vec::new(),
        },
    }
}

/// Both providers, Claude first.
fn config() -> Config {
    let claude = Provider::new(&llm::Anthropic, "http://claude.test", "ck");
    let gpt = Provider::new(&llm::OpenAi, "http://gpt.test/v1", "gk");
    Config {
        providers: vec![Arc::new(claude), Arc::new(gpt)],
        model: Some("claude-opus-5-6".into()),
        ..Config::default()
    }
}

/// Its servers keep a conversation for five minutes, and longer if asked to.
fn forgetful(config: &mut Config, warms: bool) {
    for p in &mut config.providers {
        let p = Arc::make_mut(p);
        (p.keeps, p.warms) = (Some(Duration::from_mins(5)), warms);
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
    saying(seed, term, fs, server, config, None)
}

/// [`session`], beginning with a message.
fn saying(
    seed: u64,
    term: ScriptTerm,
    fs: Arc<MemFs>,
    server: &Arc<Server>,
    config: Config,
    first: Option<&str>,
) -> Ran {
    let record = term.seen();
    let sim = Sim::new(seed).time_limit(Duration::from_secs(3600));
    let first = first.map(str::to_owned);
    let keep = os::Terminal::is_interactive(&term).then(|| keep(&Memory::default()));
    let run = async {
        let hub = hub_on(&fs, keep, server, config, false);
        run(caps(term, &hub), first).await
    };
    let status = sim.block_on(run).unwrap();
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
fn up_keeps_to_its_column_across_a_shorter_row() {
    let term = ScriptTerm::new(60, 12)
        .bytes(5 * MS, b"abcdef\nx\nabcdef")
        .bytes(5 * MS, b"\x1b[A")
        .bytes(5 * MS, b"\x1b[A")
        .bytes(5 * MS, b"Z\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(3, term, Arc::new(MemFs::new()), &Arc::default(), config());
    assert!(r.has("> abcdefZ"), "{:?}", r.lines());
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

/// The file is added to, not written anew: what is in it stays as it is.
#[test]
fn what_is_entered_is_added_to_the_history() {
    let entered = |before: Option<&str>| {
        let fs = Arc::new(MemFs::new());
        if let Some(before) = before {
            fs.insert("/state/harness/history", before);
        }
        let term = ScriptTerm::new(60, 10)
            .typed(5 * MS, "one\r")
            .typed(Duration::from_secs(1), "one\r")
            .typed(Duration::from_secs(1), "a\\b\r")
            .bytes(Duration::from_secs(1), b"\x04");
        session(1, term, Arc::clone(&fs), &Arc::default(), config());
        String::from_utf8(fs.get("/state/harness/history").unwrap()).unwrap()
    };
    let new = "one\na\\\\b\n";
    assert_eq!(entered(None), format!("{}{new}", edit::HISTORY_HEADER));
    // Another program's line, and one that was cut short.
    for (before, between) in [("# mine\nold\n", ""), ("old\ncu", "\n")] {
        assert_eq!(entered(Some(before)), format!("{before}{between}{new}"));
    }
    // One that got too long loses what is forgotten.
    let long = "# x\n".repeat(600_000);
    assert_eq!(
        entered(Some(&long)),
        format!("{}{new}", edit::HISTORY_HEADER)
    );
}

#[test]
fn first_message_and_typing_during_the_reply() {
    let long = "one two three four five six seven eight nine ten";
    let term = ScriptTerm::new(50, 10)
        .typed(3 * MS, "abc")
        .bytes(Duration::from_secs(2), b"\x04");
    let fs = Arc::new(MemFs::new());
    let r = saying(3, term, fs, &Arc::default(), config(), Some(long));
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
fn a_refused_key_still_ends_the_search() {
    let term = ScriptTerm::new(60, 14)
        .bytes(MS, b"\x12") // Ctrl+R
        .bytes(MS, b"\x19") // Ctrl+Y, and nothing was cut
        .bytes(MS, b"\x04");
    let r = session(9, term, Arc::new(MemFs::new()), &Arc::default(), config());
    let shots = r.seen.lock().unwrap().shots.clone();
    assert!(shots[1].contains("search"), "{}", shots[1]);
    assert!(!shots[2].contains("search"), "{}", shots[2]);
}

#[test]
fn resize_and_suspend_keep_the_session_alive() {
    let term = ScriptTerm::new(40, 10)
        .typed(MS, "some text that is long enough to wrap the row")
        .then(MS, TermEvent::Resize(Size::new(20, 6)))
        .bytes(MS, b"\x1a") // Ctrl+Z
        .then(MS, TermEvent::Resize(Size::new(50, 12)))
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

/// What is under a reply of the server's.
const ONE: &str = "\u{2500}\u{2500}\u{2500}\u{2500} 42 in (30 cached) \u{b7} 7 out";

#[test]
fn both_providers_keep_one_conversation() {
    for seed in 0..4 {
        let server = Server::with([text("Hello there"), text("Hello again")]);
        let term = ScriptTerm::new(60, 12)
            .typed(MS, "hi\r")
            .typed(Duration::from_secs(1), "/model gpt-9")
            .bytes(50 * MS, b"\r")
            .typed(MS, "again\r")
            .typed(Duration::from_secs(1), "/usage\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let r = session(seed, term, Arc::default(), &server, config());
        assert_eq!(r.status, 0);
        assert!(r.line_index("Hello there") < r.line_index("model: openai/gpt-9"));
        assert!(r.has("Hello again"), "{:?}", r.lines());
        // Each reply ends with its tokens; `/usage` has all of them.
        let ends = r.lines().iter().filter(|l| *l == ONE).count();
        assert_eq!(ends, 2, "{:?}", r.lines());
        let all = "84 in (60 cached) \u{b7} 14 out \u{b7} context 42";
        assert!(r.lines().iter().any(|l| l == all), "{:?}", r.lines());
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
        // One tool after the other, each cut to its start and its end.
        let lines = r.lines();
        let from = r.line_index("Let me count.");
        let to = r.line_index("Done.");
        let shown: Vec<&str> = lines[from..to].iter().map(String::as_str).collect();
        let want = [
            "Let me count.",
            "",
            "count {\"to\":14}",
            "  line 1",
            "  line 2",
            "  line 3",
            "  \u{2026} 8 more lines",
            "  line 12",
            "  line 13",
            "  line 14",
            "",
            "count {}",
            "  nothing to count",
            "",
            "count {\"to\":2}",
            "  line 1",
            "  line 2",
            "",
        ];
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
        .typed(MS, "/model gpt")
        .bytes(50 * MS, b"\r") // accept the only match
        .bytes(MS, b"\r")
        .bytes(100 * MS, b"\x04");
    let r = session(6, term, Arc::default(), &Arc::default(), config());
    assert!(r.has("model: openai/gpt-a"), "{:?}", r.lines());
    let term = ScriptTerm::piped().bytes(MS, b"/model\n/model gpt-a\n/effort\n");
    let out = "model: anthropic/claude-opus-5-6\n  anthropic/claude-a  Claude A\n  \
               openai/gpt-a\nmodel: openai/gpt-a\neffort: default\n";
    assert_eq!(piped(term, &Arc::default(), config()), (0, out.to_owned()));
}

/// No server says what it has: that is said once, not asked again and again
/// while the picker is open.
#[test]
fn models_nobody_lists_are_asked_for_once() {
    let server = Arc::new(Server {
        secretive: true,
        ..Server::default()
    });
    let term = ScriptTerm::new(60, 20)
        .typed(MS, "/model\r")
        .bytes(Duration::from_secs(5), b"\x1b")
        .bytes(Duration::from_secs(1), b"\x04");
    session(1, term, Arc::default(), &server, config());
    let providers = config().providers.len();
    assert_eq!(server.listed.load(Ordering::Relaxed), providers);
}

/// `/model` and `/effort` alone ask, in place of the input line; what was
/// typed there meanwhile is not lost.
#[test]
fn pickers_choose_the_model_and_the_effort() {
    for seed in 0..4 {
        let server = Server::with([text("a")]);
        let term = ScriptTerm::new(60, 20)
            .typed(MS, "/effort\r")
            .bytes(50 * MS, b"\x1b[B\r") // the one after the default
            .typed(50 * MS, "/model\r")
            .typed(50 * MS, "nothing like it")
            .bytes(50 * MS, b"\x15gpt\r")
            .typed(50 * MS, "/model\r")
            .bytes(50 * MS, b"\x1b") // no, leave it
            .typed(50 * MS, "hi\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let r = session(seed, term, Arc::default(), &server, config());
        assert!(r.has("\u{b7} low effort"), "{:?}", r.lines());
        assert!(r.has("model: openai/gpt-a"), "{:?}", r.lines());
        assert!(!r.has("Enter picks"), "the picker is gone: {:?}", r.lines());
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!((&*asked[0].1.model, &*asked[0].1.users[0]), ("gpt-a", "hi"));
    }
}

/// Two terminals, one after the other, on a hub that outlives them: `first`
/// goes, `second` comes `after` it started.
fn two_terminals(
    seed: u64,
    server: &Arc<Server>,
    first: ScriptTerm,
    second: ScriptTerm,
    after: Duration,
) -> [Vec<String>; 2] {
    let screens = [first.seen(), second.seen()];
    let sim = Sim::new(seed).time_limit(Duration::from_secs(3600));
    sim.block_on(async {
        let hub = hub(server, config(), true);
        let mut one = std::pin::pin!(run(caps(first, &hub), None));
        let mut two = std::pin::pin!(async {
            rt::sleep(after).await;
            run(caps(second, &hub), None).await
        });
        let (mut one_is, mut two_is) = (None, None);
        std::future::poll_fn(|cx| {
            if one_is.is_none()
                && let Poll::Ready(r) = one.as_mut().poll(cx)
            {
                one_is = Some(r.unwrap());
            }
            if two_is.is_none()
                && let Poll::Ready(r) = two.as_mut().poll(cx)
            {
                two_is = Some(r.unwrap());
            }
            if one_is.is_some() && two_is.is_some() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        assert_eq!((one_is, two_is), (Some(0), Some(0)));
    });
    assert!(sim.panicked().is_empty(), "a task panicked");
    screens.map(|s| s.lock().unwrap().screen.transcript())
}

const LONG: &str = "a b c d e f g h i j k l m n o p q r s t u v w x y z";

/// What is kept on `disk`.
fn keep(disk: &Memory) -> Keep {
    Keep {
        store: Store::new(Arc::new(disk.clone())),
        history: PathBuf::from("/state/harness/history"),
        clock: || rt::now().since_origin(),
    }
}

/// [`session`] on a hub of its own that keeps sessions on `disk`.
fn kept(disk: &Memory, seed: u64, term: ScriptTerm, server: &Arc<Server>, config: Config) -> Ran {
    let record = term.seen();
    let sim = Sim::new(seed).time_limit(Duration::from_secs(3600));
    // (Another process, another day.)
    let status = sim.block_on(async {
        rt::sleep(Duration::from_hours(48) * seed as u32 / 100).await;
        let hub = hub_on(&Arc::default(), Some(keep(disk)), server, config, false);
        run(caps(term, &hub), None).await
    });
    assert!(sim.panicked().is_empty(), "a task panicked");
    Ran {
        status: status.unwrap(),
        seen: record,
        fs: Arc::default(),
    }
}

/// The hub is gone, and the session goes on: the model reads what it did,
/// the user sees what they saw.
#[test]
fn a_session_goes_on_from_disk() {
    let sec = Duration::from_secs(1);
    let disk = Memory::default();
    let server = Server::with([
        calls(&[r#"{"to":2}"#, r#"{"to":0}"#]),
        text("two it is"),
        text("fine"),
    ]);
    let term = ScriptTerm::new(90, 30)
        .bytes(MS, b"/model gpt-a\r")
        .typed(sec, "count to two\r")
        .bytes(3 * sec, b"\x04");
    let _ = kept(&disk, 1, term, &server, config());
    let [(_, name, _)] = &disk.files()[..] else {
        panic!("one file");
    };
    let id = name
        .trim_end_matches(".jsonl")
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned();
    let term = ScriptTerm::new(90, 40)
        .bytes(MS, b"/resume\r")
        .bytes(sec, b"\r")
        .typed(sec, "and on\r")
        .bytes(sec, b"/rewind 1\r")
        .bytes(sec, b"\x15")
        .typed(sec, "anew\r")
        .bytes(sec, b"/resume nope\r")
        .bytes(sec, b"\x04");
    let r = kept(&disk, 2, term, &server, config());
    assert!(r.showed("ago") && !r.has(&id), "{:?}", r.lines());
    for want in [
        "> count to two",
        "count {",
        "two it is",
        "> and on",
        "no session nope",
    ] {
        assert!(r.has(want), "{want}: {:?}", r.lines());
    }
    let asked = server.asked.lock().unwrap();
    let users: Vec<_> = asked.iter().map(|a| a.1.users.join("|")).collect();
    assert_eq!(users[2..], ["count to two|and on", "anew"]);
    assert!(asked.iter().all(|a| a.1.model == "gpt-a"));
    // The way not taken is still there.
    let [(_, _, bytes)] = &disk.files()[..] else {
        panic!("still one file");
    };
    assert!(str::from_utf8(bytes).unwrap().contains("and on"));
}

/// A long one goes on from its summary, which says where the rest is; and a
/// fork from the file of the other.
#[test]
fn a_fork_of_a_summary_goes_on_from_disk() {
    let sec = Duration::from_secs(1);
    let disk = Memory::default();
    let server = Server::with(["one", "THE GIST", "two", "three"].map(cached));
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "first\r")
        .bytes(sec, b"/compact\r")
        .typed(sec, "second\r")
        .bytes(sec, b"/fork\r")
        .typed(sec, "third\r")
        .bytes(sec, b"\x04");
    let _ = kept(&disk, 1, term, &server, config());
    let files = disk.files();
    assert_eq!(files.len(), 2);
    let forked = files
        .iter()
        .find(|f| str::from_utf8(&f.2).unwrap().contains("third"));
    let id = forked.unwrap().1.trim_end_matches(".jsonl").to_owned();
    let term = ScriptTerm::new(90, 40)
        .bytes(MS, format!("/resume {id}\r").as_bytes())
        .typed(sec, "fourth\r")
        .bytes(sec, b"\x04");
    let r = kept(&disk, 2, term, &server, config());
    let asked = server.asked.lock().unwrap();
    let users = &asked.last().unwrap().1.users;
    assert!(
        users[0].contains("THE GIST") && users[0].contains(".jsonl"),
        "{users:?}"
    );
    assert_eq!(users[1..], ["second", "third", "fourth"]);
    for want in ["> first", "one", "compacted", "> second", "> third"] {
        assert!(r.has(want), "{want}: {:?}", r.lines());
    }
}

/// Long requests go out compressed, and again as they are where something
/// on the way does not take that.
#[test]
fn long_requests_are_compressed() {
    let mut config = config();
    for p in &mut config.providers {
        Arc::make_mut(p).packs = "gzip";
    }
    let server = Server::with(["one", "two"].map(text));
    let long = format!("{}\r", "all work and no play ".repeat(2_000));
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "short\r")
        .bytes(Duration::from_secs(1), long.as_bytes())
        .bytes(Duration::from_secs(5), b"\x04");
    let r = session(3, term, Arc::default(), &server, config);
    assert!(r.has("two"), "{:?}", r.lines());
    assert_eq!(server.asked.lock().unwrap().len(), 2);
    let packed = server.packed.lock().unwrap();
    // (Unless the OS has no such library.)
    assert!(
        packed.len() <= 1 && packed.iter().all(|&n| n < 10_000),
        "{packed:?}"
    );
    assert!(!cfg!(target_os = "linux") || packed.len() == 1);
}

/// The conversation goes on, and the user hears that it is not saved.
#[test]
fn a_full_disk_is_said_once() {
    let sec = Duration::from_secs(1);
    let disk = Memory::default();
    disk.set_faults(|op| matches!(op, Op::Append(n) if n > 900).then_some(9));
    let server = Server::with(["one", "two"].map(text));
    let term = ScriptTerm::new(90, 30)
        .typed(MS, &format!("{}\r", "long ".repeat(300)))
        .typed(sec, "again\r")
        .bytes(sec, b"\x04");
    let r = kept(&disk, 1, term, &server, config());
    let said = r
        .lines()
        .iter()
        .filter(|l| l.contains("not saved any more"))
        .count();
    assert_eq!(said, 1, "{:?}", r.lines());
    assert!(r.has("two"));
}

/// Leaving during a reply asks; it goes on in the background, and whoever
/// resumes the session sees all of it, and can go on with it.
#[test]
fn a_reply_goes_on_in_the_background() {
    for seed in 0..8 {
        let server = Arc::<Server>::default();
        let first = ScriptTerm::new(70, 20)
            .typed(MS, &format!("{LONG}\r"))
            .bytes(60 * MS, b"\x04") // asks
            .bytes(20 * MS, b"\r"); // the first choice
        let second = ScriptTerm::new(70, 20)
            .typed(MS, "/resume\r")
            .bytes(50 * MS, b"\r") // the only one
            .typed(Duration::from_secs(2), "more\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let after = Duration::from_millis(300);
        let [one, two] = two_terminals(seed, &server, first, second, after);
        let has = |lines: &[String], want: &str| lines.iter().any(|l| l.contains(want));
        assert!(has(&one, "still running in the background"), "{one:?}");
        assert!(!one.iter().any(|l| l == LONG), "it left before the end");
        assert!(has(&two, "another session is still here"), "{two:?}");
        assert!(has(&two, &format!("> {LONG}")), "{two:?}");
        let whole = two.iter().filter(|l| *l == LONG).count();
        assert_eq!(whole, 1, "the whole reply, once: {two:?}");
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[1].1.users, [LONG, "more"], "the same conversation");
    }
}

/// Two terminals on one session show the same, whoever types.
#[test]
fn terminals_on_one_session_see_the_same() {
    for seed in 0..8 {
        let server = Arc::<Server>::default();
        let first = ScriptTerm::new(70, 30)
            .typed(MS, "one two three\r")
            .bytes(Duration::from_secs(4), b"\x04");
        let second = ScriptTerm::new(70, 30)
            .typed(MS, "/resume\r")
            .bytes(50 * MS, b"\r")
            .bytes(500 * MS, b"four five six\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let after = Duration::from_millis(500);
        let both = two_terminals(seed, &server, first, second, after);
        for lines in &both {
            let at = |want: &str| lines.iter().position(|l| l == want);
            let said = ["one two three", "four five six"];
            let at: Vec<_> = said
                .iter()
                .flat_map(|t| [at(&format!("> {t}")), at(t)])
                .collect();
            assert!(
                at.iter().all(Option::is_some) && at.is_sorted(),
                "{both:#?}"
            );
        }
    }
}

/// Stopping instead ends the reply and the session.
#[test]
fn a_reply_can_be_stopped_on_the_way_out() {
    let first = ScriptTerm::new(70, 20)
        .typed(MS, &format!("{LONG}\r"))
        .bytes(60 * MS, b"\x04")
        .bytes(20 * MS, b"\x1b") // no, stay
        .bytes(100 * MS, b"\x04")
        .bytes(20 * MS, b"\x1b[B\r"); // the second choice
    let second = ScriptTerm::new(70, 20)
        .typed(MS, "/resume\r")
        .bytes(50 * MS, b"\x1b")
        .bytes(MS, b"\x04");
    let after = Duration::from_millis(500);
    let [one, two] = two_terminals(3, &Arc::default(), first, second, after);
    assert!(!one.iter().any(|l| l == LONG || l.contains("background")));
    assert!(
        !two.iter().any(|l| l.contains("another session")),
        "{two:?}"
    );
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
        .typed(MS, "four\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let r = session(11, term, Arc::default(), &server, config());
    let high = "model: anthropic/claude-opus-5-6 \u{b7} high effort";
    assert!(r.has(high), "{:?}", r.lines());
    assert!(
        r.has("model: openai/gpt-4o \u{b7} odd effort"),
        "{:?}",
        r.lines()
    );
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
    piped_saying(term, server, config, None)
}

fn piped_saying(
    term: ScriptTerm,
    server: &Arc<Server>,
    config: Config,
    first: Option<&str>,
) -> (u8, String) {
    let r = saying(10, term, Arc::default(), server, config, first);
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
    assert_eq!(
        piped_saying(term, &Arc::default(), config(), Some(" hi there ")),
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
    assert!(!r.has("to edit what waits"), "{lines:?}");
}

/// What is said while a tool runs goes along with its result, all at once,
/// and shows where the model heard it.
#[test]
fn messages_steer_a_running_turn() {
    for (seed, model) in [(1, "claude-a"), (2, "gpt-a")] {
        let server = Server::with([calls(&[r#"{"to":99}"#]), text("Fine.")]);
        let term = ScriptTerm::new(60, 60)
            .typed(MS, "count\r")
            .bytes(300 * MS, b"only odd ones\r")
            .bytes(100 * MS, b"and slowly\r")
            .bytes(Duration::from_secs(5), b"\x04");
        let config = Config {
            model: Some(model.into()),
            ..config()
        };
        let r = session(seed, term, Arc::default(), &server, config);
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "no turn of its own");
        assert_eq!(asked[1].1.users, ["count", "only odd onesand slowly"]);
        let at = ["line 99", "> only odd ones", "> and slowly", "Fine."];
        assert!(at.map(|l| r.line_index(l)).is_sorted(), "{:?}", r.lines());
        assert_eq!(r.lines().iter().filter(|l| l.contains("slowly")).count(), 1);
        assert!(!r.has("Esc to"));
    }
}

/// What waits is above the input; Up takes all of it back to be edited, in
/// front of what is being typed, and the model never hears of it.
#[test]
fn up_takes_back_what_waits() {
    for seed in 0..8 {
        let server = Server::with([calls(&[r#"{"to":99}"#]), text("Fine.")]);
        let term = ScriptTerm::new(60, 60)
            .typed(MS, "count\r")
            .bytes(300 * MS, b"only odd ones\r")
            .bytes(20 * MS, b"/usage\r")
            .bytes(20 * MS, b"and slowly\r")
            .bytes(20 * MS, b"draft")
            .bytes(20 * MS, b"\x1b[A")
            .bytes(Duration::from_secs(5), b" now\r")
            .bytes(Duration::from_secs(5), b"\x04");
        let r = session(seed, term, Arc::default(), &server, config());
        let raw = String::from_utf8_lossy(&r.seen.lock().unwrap().bytes).into_owned();
        let waits = "> \x1b[0m\x1b[2monly odd ones\x1b[0m\r\n\x1b[2m> \x1b[0m\x1b[2m/usage\x1b[0m";
        assert!(raw.contains(waits), "{raw:?}");
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked[1].1.users, ["count"], "it was not heard");
        let edited = "only odd ones\n/usage\nand slowly\ndraft now";
        assert_eq!(asked[2].1.users.last().unwrap(), edited);
        assert_eq!(asked.len(), 3);
    }
}

/// Esc stops the turn, and what waits begins the next, all at once.
#[test]
fn esc_sends_what_waits() {
    let server = Server::with([calls(&[r#"{"to":9999}"#]), text("Fine.")]);
    let term = ScriptTerm::new(60, 60)
        .typed(MS, "count\r")
        .bytes(300 * MS, b"only odd ones\r")
        .bytes(MS, b"and slowly\r")
        .bytes(MS, b"\x1b[27u")
        .bytes(Duration::from_secs(5), b"\x04");
    let r = session(5, term, Arc::default(), &server, config());
    let asked = server.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[1].1.users.last().unwrap(), "only odd onesand slowly");
    let at = ["cancelled", "> only odd ones", "> and slowly", "Fine."];
    assert!(at.map(|l| r.line_index(l)).is_sorted(), "{:?}", r.lines());
}

/// Enter and Esc at once: the reply is stopped, not just hidden.
#[test]
fn a_message_can_be_stopped_right_away() {
    let server = Server::with([text("one two three four five six"), text("Fine.")]);
    let term = ScriptTerm::new(60, 30)
        .bytes(MS, b"go")
        .bytes(MS, b"\r")
        .bytes(Duration::ZERO, b"\x1b[27u")
        .bytes(Duration::from_secs(1), b"again\r")
        .bytes(Duration::from_secs(5), b"\x04");
    let r = session(3, term, Arc::default(), &server, config());
    assert!(
        r.line_index("cancelled") < r.line_index("> again"),
        "{:?}",
        r.lines()
    );
}

/// A reply to a prompt most of which was in the cache.
fn cached(s: &str) -> Answer {
    Answer::Say(Script {
        text: vec![s.to_owned()],
        cached: 120_000,
        ..Script::default()
    })
}

impl Ran {
    /// Whether that was on the screen at some time.
    fn showed(&self, want: &str) -> bool {
        let bytes = &self.seen.lock().unwrap().bytes;
        String::from_utf8_lossy(bytes).contains(want)
    }
}

fn models(server: &Server) -> Vec<String> {
    let asked = server.asked.lock().unwrap();
    asked.iter().map(|a| a.1.model.clone()).collect()
}

/// Another model has to read the conversation again: that is asked first,
/// once there is something to lose.
#[test]
fn switching_asks_before_it_breaks_the_cache() {
    let sec = Duration::from_secs(1);
    // What answers the question, and the models asked before and after.
    for (answer, want) in [
        ("\r", &["claude-opus-5-6", "gpt-6-sol"][..]),
        ("\x1b", &["claude-opus-5-6", "claude-opus-5-6"]),
        ("\x1b[A\r", &["claude-opus-5-6", "claude-opus-5-6"]),
        (
            "\x1b[B\r",
            &["claude-opus-5-6", "claude-opus-5-6", "gpt-6-sol"],
        ),
    ] {
        let server = Server::with(["one", "two", "three"].map(cached));
        let term = ScriptTerm::new(90, 30)
            .typed(MS, "/model claude-opus-5-6\r") // nothing said yet
            .typed(MS, "hi\r")
            .typed(sec, "/model claude-opus-5-6\r") // no change
            .typed(MS, "/model gpt-6-sol\r")
            .bytes(sec, answer.as_bytes())
            .typed(sec, "so\r")
            .bytes(sec, b"\x04");
        let r = session(3, term, Arc::default(), &server, config());
        assert_eq!(models(&server), want, "{:?}", r.lines());
        assert!(r.showed("this breaks the prompt cache"));
        assert!(r.showed("reads 120.0k tokens again"));
        assert!(r.showed("keep anthropic/claude-opus-5-6"));
        assert_eq!(
            r.has("model: openai/gpt-6-sol"),
            want.last() == Some(&"gpt-6-sol")
        );
    }
}

#[test]
fn effort_asks_too_unless_the_cache_is_gone() {
    let sec = Duration::from_secs(1);
    for (wait, asks) in [(sec, true), (Duration::from_mins(6), false)] {
        let server = Server::with(["one", "two"].map(cached));
        let mut config = config();
        forgetful(&mut config, false);
        let mut term = ScriptTerm::new(90, 30)
            .typed(MS, "hi\r")
            .bytes(wait, b"/effort low \r");
        if asks {
            term = term.bytes(sec, b"\r");
        }
        let term = term.typed(sec, "so\r").bytes(sec, b"\x04");
        let r = session(3, term, Arc::default(), &server, config);
        assert_eq!(r.showed("this may break the prompt cache"), asks);
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked[1].1.effort.as_deref(), Some("low"));
    }
}

/// The conversation goes back to before a message, which is there to be said
/// in other words.
#[test]
fn rewind_goes_back_to_before_a_message() {
    let sec = Duration::from_secs(1);
    let server = Server::with(["one", "two", "three"].map(cached));
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "first\r")
        .typed(sec, "second\r")
        .bytes(sec, b"/rewind\r")
        // The last message is on top.
        .bytes(sec, b"\r")
        .typed(sec, " thoughts\r")
        .bytes(sec, b"/rewind 7\r")
        .bytes(sec, b"/usage\r")
        .bytes(sec, b"\x04");
    let r = session(3, term, Arc::default(), &server, config());
    assert!(r.showed("back to before: second"), "{:?}", r.lines());
    assert!(r.has("no message 7"), "{:?}", r.lines());
    assert!(r.has("360.0k in"), "it was paid for: {:?}", r.lines());
    let asked = server.asked.lock().unwrap();
    let users: Vec<_> = asked.iter().map(|a| a.1.users.join("|")).collect();
    assert_eq!(users, ["first", "first|second", "first|second thoughts"]);
}

/// What a tool left running is heard of when it ends, with a turn under way
/// or without one; it is no message to go back to.
#[test]
fn news_from_the_background_are_heard() {
    let sec = Duration::from_secs(1);
    for busy in [false, true] {
        let slow = Script {
            text: vec!["word ".to_owned(); 400],
            calls: vec![("count".to_owned(), r#"{"to":2}"#.to_owned())],
            ..Script::default()
        };
        let more = if busy {
            vec![Answer::Say(slow)]
        } else {
            vec![]
        };
        let answers = [calls(&[r#"{"to":1}"#])].into_iter().chain(more);
        let server = Server::with(answers.chain(["left it", "heard it"].map(text)));
        let term = ScriptTerm::new(90, 30)
            .typed(MS, "go\r")
            .bytes(10 * sec, b"/rewind 2\r")
            .bytes(sec, b"\x04");
        let r = session(3, term, Arc::default(), &server, config());
        let asked = server.asked.lock().unwrap();
        let last = asked.last().unwrap().1.users.join("|");
        assert_eq!(last, "go|one is over\nand done", "{:?}", r.lines());
        assert_eq!(asked.len(), 3);
        assert!(r.has("one is over") && !r.has("> one is over"));
        assert!(r.has("no message 2"));
    }
}

/// Its steps are seen, its report is the result, and it is paid for.
#[test]
fn an_agent_does_a_task_and_reports() {
    let agents = |inputs: &[&str]| {
        let call = |i: &&str| ("agent".to_owned(), (*i).to_owned());
        Answer::Say(Script {
            calls: inputs.iter().map(call).collect(),
            ..Script::default()
        })
    };
    for fork in [false, true] {
        let input = format!(r#"{{"task":"look around\nwell","fork":{fork}}}"#);
        let answers = [
            agents(&[&input]),
            calls(&[r#"{"to":2}"#]),
            text("all is well"),
        ];
        // (It has none of its own.)
        let answers = answers
            .into_iter()
            .chain([text("good"), agents(&["{}"]), text("bad")]);
        let server = Server::with(answers);
        let term = ScriptTerm::new(90, 40)
            .typed(MS, "go\r")
            .bytes(Duration::from_secs(3), b"/usage\r")
            .typed(Duration::from_secs(1), "again\r")
            .bytes(Duration::from_secs(3), b"\x04");
        let r = session(3, term, Arc::default(), &server, config());
        let asked = server.asked.lock().unwrap();
        let users = |i: usize| asked[i].1.users.join("|");
        assert_eq!(users(1).starts_with("go|"), fork, "{}", users(1));
        assert!(users(1).contains("look around\nwell"), "{}", users(1));
        assert_eq!(asked[2].1.results, ["counted to 2"]);
        assert_eq!(users(3), "go");
        assert_eq!(asked[3].1.results, ["all is well"]);
        assert!(r.has("agent: look around"), "{:?}", r.lines());
        assert!(r.showed("count {"));
        assert!(asked[5].1.results[0].contains("bad input"));
        assert_eq!(asked.len(), 6);
    }
}

/// Leaving off stops the agents as well.
#[test]
fn a_cancelled_agent_is_gone() {
    let call = |_| ("agent".to_owned(), r#"{"task":"count"}"#.to_owned());
    let agents = Answer::Say(Script {
        calls: (0..9).map(call).collect(),
        ..Script::default()
    });
    let long = || calls(&[r#"{"to":100000}"#]);
    let server = Server::with([agents].into_iter().chain((0..8).map(|_| long())));
    let term = ScriptTerm::new(90, 60)
        .typed(MS, "go\r")
        .bytes(Duration::from_secs(5), b"\x1b")
        .typed(Duration::from_secs(1), "so?\r")
        .bytes(Duration::from_secs(3), b"\x04");
    let r = session(3, term, Arc::default(), &server, config());
    let asked = server.asked.lock().unwrap();
    assert_eq!(asked.len(), 10, "one was too many: {:?}", r.lines());
    let results = &asked[9].1.results;
    assert!(r.has("8 agents are at work already"), "{results:?}");
    assert_eq!(asked[9].1.users[0], "go");
}

/// Both sessions go on from where they parted.
#[test]
fn a_fork_leaves_the_session_as_it_is() {
    let sec = Duration::from_secs(1);
    let server = Server::with(["one", "two", "three"].map(cached));
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "first\r")
        .bytes(sec, b"/fork\r")
        .typed(sec, "here\r")
        .bytes(sec, b"/resume 1\r")
        .typed(sec, "there\r")
        .bytes(sec, b"\x04");
    let r = session(3, term, Arc::default(), &server, config());
    let asked = server.asked.lock().unwrap();
    let users: Vec<_> = asked.iter().map(|a| a.1.users.join("|")).collect();
    assert_eq!(
        users,
        ["first", "first|here", "first|there"],
        "{:?}",
        r.lines()
    );
}

/// The model goes on from its summary, and what was said meanwhile follows.
#[test]
fn compact_sums_the_conversation_up() {
    for seed in 0..4 {
        let server = Server::with(["one", "THE GIST", "two"].map(cached));
        let sec = Duration::from_secs(1);
        let term = ScriptTerm::new(90, 30)
            .typed(MS, "/compact\r")
            .typed(sec, "hi\r")
            .typed(sec, "/compact the names\r")
            .typed(MS, "go on\r")
            .bytes(sec, b"/usage\r")
            .bytes(sec, b"\x04");
        let r = session(seed, term, Arc::default(), &server, config());
        assert!(r.has("nothing to compact yet"), "{:?}", r.lines());
        assert!(r.showed("compacting"));
        assert!(!r.has("THE GIST"), "it is the model's own");
        let done = r.line_index("compacted: 120.0k tokens \u{2192} about ");
        assert!(done < r.line_index("> go on"), "{:?}", r.lines());
        assert!(r.has("360.0k in"), "all of it counts: {:?}", r.lines());
        let asked = server.asked.lock().unwrap();
        let users: Vec<_> = asked.iter().map(|a| &a.1.users[..]).collect();
        let [_, [hi, ask], [gist, go_on]] = users[..] else {
            panic!("{users:?}");
        };
        assert_eq!((&**hi, &**go_on), ("hi", "go on"));
        assert!(ask.ends_with("the names") && gist.ends_with("THE GIST"));
    }
}

/// Left alone, a long conversation is summed up before the cache forgets
/// it: once, and not if the user says something or stops it.
#[test]
fn an_idle_conversation_is_compacted_once() {
    for (compact, said) in [(100_000, 2), (200_000, 1), (0, 1)] {
        let server = Server::with(["one", "THE GIST"].map(cached));
        let mut config = config();
        config.compact = compact;
        forgetful(&mut config, false);
        let term = ScriptTerm::new(90, 30)
            .typed(MS, "hi\r")
            .bytes(Duration::from_mins(4), b"dra")
            .bytes(Duration::from_mins(20), b"\x03\x04");
        let r = session(3, term, Arc::default(), &server, config);
        assert_eq!(models(&server).len(), said, "{:?}", r.lines());
        assert_eq!(r.has("compacted: 120.0k"), said == 2);
        assert_eq!(r.has("the prompt cache is about to expire"), said == 2);
    }
}

/// Before that it is kept in the cache for half an hour, at any length that
/// is worth it, and nobody sees it but in what it cost.
#[test]
fn an_idle_conversation_is_kept_warm() {
    let min = Duration::from_mins(1);
    // When the user is back, and what was asked in the meantime.
    for (compact, back, pings, sums) in [
        (100_000, 20, 4, 0),
        (100_000, 50, 6, 1),
        (200_000, 50, 6, 0),
        (0, 50, 0, 0),
    ] {
        let server = Server::with(["one", "THE GIST"].map(cached));
        let mut config = config();
        config.compact = compact;
        forgetful(&mut config, true);
        let term = ScriptTerm::new(90, 30)
            .typed(MS, "hi\r")
            .bytes(back * min, b"/usage\r")
            .bytes(MS * 100, b"\x04");
        let r = session(3, term, Arc::default(), &server, config);
        let asked = server.asked.lock().unwrap();
        let warm: Vec<_> = asked.iter().filter(|a| a.1.warm).collect();
        assert_eq!((warm.len(), asked.len() - warm.len()), (pings, 1 + sums));
        assert!(warm.iter().all(|a| a.1.users == ["hi"] && !a.1.stream));
        assert_eq!(r.has("compacted: "), sums == 1, "{:?}", r.lines());
        let input = 120 * (1 + pings + sums);
        assert!(r.has(&format!("{input}.0k in")), "{:?}", r.lines());
    }
}

/// The turn goes on by itself when the model cannot read much more.
#[test]
fn a_full_window_is_compacted_in_the_turn() {
    let Answer::Say(mut first) = cached("one") else {
        panic!("no reply");
    };
    first.calls = vec![("count".to_owned(), r#"{"to":2}"#.to_owned())];
    let server = Arc::new(Server {
        answers: Mutex::new([Answer::Say(first), cached("THE GIST"), cached("two")].into()),
        window: 130_000,
        ..Server::default()
    });
    let sec = Duration::from_secs(1);
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "/model\r") // asks what there is
        .bytes(sec, b"\x1b")
        .typed(sec, "/model claude-a\r")
        .typed(sec, "hi\r")
        .bytes(5 * sec, b"\x04");
    let r = session(3, term, Arc::default(), &server, config());
    let why = r.line_index("about as long as the model can read: compacting");
    let done = r.line_index("compacted: 120.0k tokens \u{2192} about ");
    assert!(r.line_index("line 2") < why && why < done && done < r.line_index("two"));
    assert!(!r.has("THE GIST") && r.has("360.0k in"), "{:?}", r.lines());
    assert_eq!(models(&server), ["claude-a"; 3]);
}

/// So it is while a tool takes long: the next request is sure to come.
#[test]
fn the_cache_is_kept_while_a_tool_runs() {
    let Answer::Say(mut first) = cached("one") else {
        panic!("no reply");
    };
    first.calls = vec![("count".to_owned(), r#"{"to":60000}"#.to_owned())];
    let server = Server::with([Answer::Say(first), cached("two")]);
    let mut config = config();
    config.compact = 100_000;
    forgetful(&mut config, true);
    let term = ScriptTerm::new(90, 30)
        .typed(MS, "hi\r")
        .bytes(Duration::from_mins(11), b"\x04");
    let r = session(3, term, Arc::default(), &server, config);
    assert!(r.has("two"), "{:?}", r.lines());
    let asked = server.asked.lock().unwrap();
    let warm: Vec<_> = asked.iter().map(|a| a.1.warm).collect();
    assert_eq!(warm, [false, true, true, false]);
}

#[test]
fn piped_commands_compact_and_switch_without_asking() {
    let server = Server::with(["one", "THE GIST", "two"].map(cached));
    let input = b"hi\n/effort low\n/compact\n/model gpt-a\nso\n";
    let term = ScriptTerm::piped().bytes(MS, input);
    let (status, out) = piped(term, &server, config());
    let want = "one\nmodel: anthropic/claude-opus-5-6 \u{b7} low effort\n\
                compacted: 120.0k tokens \u{2192} about 16\nmodel: openai/gpt-a\ntwo\n";
    assert_eq!((status, &*out), (0, want));
}

/// A reply with some of everything.
const MARKDOWN: &str = "## What it does\n\nThe *painter* writes only **what is new**: see \
        [`extend_live`](src/lib.rs:932).\n\n1. It keeps `body`, the bytes it wrote.\n\
        2. It compares.\n   - A line that grew is *appended* to.\n   - Else it paints a frame.\n\n\
        > Nothing wakes while idle.\n\n```rust\n/// Rows of `n`.\nlet n: usize = 42; // answer\n\
        println!(\"{n}\");\n```\n\n| Case | Bytes | Notes |\n|---|---:|---|\n\
        | key | **40** | one row |\n| resize | 900 | `a \\| b` |\n\n\n---\nThat is all.";

/// Screens as people see them, to be read when they change:
/// `screens.txt`.
#[test]
fn what_it_looks_like() {
    let say = |title: &str, output: &str, seconds: u64, fails: bool| {
        let [title, output] = [title, output].map(json::encode);
        let input =
            format!(r#"{{"title":{title},"output":{output},"seconds":{seconds},"fails":{fails}}}"#);
        ("say".to_owned(), input)
    };
    let reply = |text: &str, calls: Vec<(String, String)>| {
        Answer::Say(Script {
            text: text.split_inclusive(' ').map(str::to_owned).collect(),
            calls,
            cached: 40_000,
            ..Script::default()
        })
    };
    let sec = Duration::from_secs(1);
    let diff = "@@ -12,4 +12,5 @@ fn paint\n     let rows = 3;\n-    let old = rows;\n\
        +    let new = rows + 1;\n+    check(new);\n }\n";
    let parts: Vec<_> = (0..9).map(|n| format!("   Compiling part{n}\n")).collect();
    let build = format!("\n{}    Finished in 12s\n", parts.concat());
    let broken = "error[E0425]: no `nwe` here\n --> src/lib.rs:12\n\n[exit code: 101]\n";
    let work = || {
        [
            reply(
                "I will change `paint` and build it.",
                vec![
                    say("edit src/lib.rs", diff, 0, false),
                    say("$ cargo build", &build, 12, false),
                ],
            ),
            reply(
                "Now the tests.",
                vec![say("$ cargo test -p paint", broken, 3, true)],
            ),
            reply("It does not build: `nwe` is a typo.", Vec::new()),
        ]
    };
    let screens = [
        (
            "a reply in Markdown, 80 columns",
            Server::with([reply(MARKDOWN, Vec::new())]),
            ScriptTerm::new(80, 44).typed(MS, "what does it do?\r"),
        ),
        (
            "a turn with tools: a diff, a build, a failure",
            Server::with(work()),
            ScriptTerm::new(80, 44)
                .typed(MS, "rename it\r")
                .then(20 * sec, TermEvent::Resumed),
        ),
        (
            "the same while the build runs and a message waits, 40 columns",
            Server::with(work()),
            ScriptTerm::new(40, 18)
                .typed(MS, "rename it\r")
                .bytes(3 * sec, b"and tell me what is slow in it\r"),
        ),
        (
            "requests that fail, and a turn that is stopped",
            Server::with([
                Answer::Status(529, r#"{"error":{"message":"overloaded"}}"#),
                Answer::Status(401, r#"{"error":{"message":"bad key"}}"#),
                reply("I look.", vec![say("$ sleep 99", "", 99, false)]),
            ]),
            ScriptTerm::new(80, 24)
                .typed(MS, "hi\r")
                .bytes(4 * sec, b"again\r")
                .bytes(4 * sec, b"\x1b")
                .bytes(sec, b"/nope\r"),
        ),
        (
            "a question",
            Arc::default(),
            ScriptTerm::new(80, 12)
                .typed(MS, "/model\r")
                .bytes(sec, b"cl"),
        ),
        (
            "commands",
            Arc::default(),
            ScriptTerm::new(80, 14).typed(MS, "/re"),
        ),
        (
            "a very small terminal",
            Server::with([reply("One line that is longer than it.", Vec::new())]),
            ScriptTerm::new(24, 5).typed(MS, "hi\r"),
        ),
    ];
    let mut all = String::new();
    for (name, server, term) in screens {
        let term = term.bytes(sec, b"\x15\x04");
        let r = session(1, term, Arc::default(), &server, config());
        let shot = r.seen.lock().unwrap().shots.pop().unwrap();
        all.extend(["\u{2550}\u{2550} ", name, "\n", shot.trim_end(), "\n\n"]);
    }
    let want = include_str!("screens.txt").replace('\r', "");
    assert!(all == want, "\n{all}");
}

/// A session with a first-party server, whose sockets fail like this: the
/// screen, what it was asked, and what went over the sockets, each message by
/// whether it had all (`all`) or only what is new (`new`).
fn wired(
    answers: Vec<Answer>,
    term: ScriptTerm,
    troubles: impl Fn(Option<&str>) -> Option<Trouble> + Send + Sync + 'static,
) -> (Vec<String>, Vec<Asked>, String) {
    let server = Server::with(answers);
    *server.troubles.lock().unwrap() = Some(Box::new(troubles));
    let mut config = config();
    Arc::make_mut(&mut config.providers[1]).sockets = true;
    config.model = Some("openai/gpt-6".into());
    let r = session(1, term, Arc::default(), &server, config);
    let asked = std::mem::take(&mut *server.asked.lock().unwrap());
    let sockets = server.sockets.lock().unwrap().take().unwrap();
    let heard = sockets.heard().into_iter().map(|m| {
        if m.len() == 1 {
            m
        } else if m.contains("previous_response_id") {
            "new".into()
        } else {
            "all".into()
        }
    });
    let heard: Vec<String> = heard.collect();
    let asked = asked.into_iter().map(|(_, asked)| asked).collect();
    (r.lines(), asked, heard.join(" "))
}

/// This goes wrong with message `nth`.
fn at(nth: usize, trouble: Trouble) -> impl Fn(Option<&str>) -> Option<Trouble> + Send + Sync {
    let count = AtomicUsize::new(0);
    move |message| {
        let now = message.is_some() && count.fetch_add(1, Ordering::Relaxed) == nth;
        now.then_some(trouble)
    }
}

/// Two rounds of tools, an answer, and one to the next message.
fn rounds() -> (Vec<Answer>, ScriptTerm) {
    let two = || calls(&[r#"{"to":2}"#]);
    let answers = vec![two(), two(), text("so far"), text("the end")];
    let term = ScriptTerm::new(80, 40)
        .typed(MS, "go\r")
        .bytes(Duration::from_secs(10), b"and?\r")
        .bytes(Duration::from_secs(10), b"\x04");
    (answers, term)
}

#[test]
fn only_what_is_new_goes_over_a_socket() {
    let (answers, term) = rounds();
    let refused = |message: Option<&str>| message.is_none().then_some(Trouble::Refused);
    let (plain, all, none) = wired(answers, term, refused);
    assert_eq!((none.as_str(), all.len()), ("", 4), "all of it by HTTP");
    let same = |lines: &[String], asked: &[Asked]| {
        assert_eq!(lines, plain);
        assert_eq!(asked, all);
    };
    let (answers, term) = rounds();
    let (lines, asked, heard) = wired(answers, term, |_| None);
    same(&lines, &asked);
    assert_eq!(heard, "+ all new new new -");
    // What the server forgot it is told again, and nobody else.
    for trouble in [Trouble::Forgets, Trouble::TooOld] {
        let (answers, term) = rounds();
        let (lines, asked, heard) = wired(answers, term, at(2, trouble));
        same(&lines, &asked);
        assert_eq!(heard, "+ all new new - + all new -", "{trouble:?}");
    }
}

/// One connection that is refused is enough, if plain requests get through.
#[test]
fn a_refused_socket_is_not_tried_again() {
    let (answers, term) = rounds();
    let tried = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&tried);
    let (_, asked, _) = wired(answers, term, move |message| {
        count.fetch_add(1, Ordering::Relaxed);
        message.is_none().then_some(Trouble::Refused)
    });
    assert_eq!((asked.len(), tried.load(Ordering::Relaxed)), (4, 1));
}

/// A reply that breaks off is gone on with as one of a plain request is.
#[test]
fn a_socket_that_ends_is_a_reply_cut_off() {
    // (One that ends at once gives no answer away.)
    for (after, sent, retry) in [
        (0, "+ all new - + all new new -", 1),
        (4, "+ all new - + all new -", 2),
    ] {
        let (answers, term) = rounds();
        let (lines, asked, heard) = wired(answers, term, at(1, Trouble::Ends(after)));
        assert_eq!(heard, sent, "{after}");
        assert!(
            lines.iter().any(|l| l.contains("the socket is gone")),
            "{lines:?}"
        );
        let last = asked[retry].users.last().unwrap();
        assert_eq!(last == agent::CUT, after > 0, "{last}");
    }
}

/// Errors that come over a socket are what they are elsewhere.
#[test]
fn a_socket_tells_errors() {
    let errors = || {
        vec![
            Answer::Status(500, r#"{"error":{"message":"busy","code":"server_error"}}"#),
            text("fine"),
            Answer::Status(
                429,
                r#"{"error":{"message":"pay","code":"insufficient_quota"}}"#,
            ),
            text("paid"),
        ]
    };
    let term = || {
        ScriptTerm::new(80, 40)
            .typed(MS, "go\r")
            .bytes(Duration::from_secs(5), b"on\r")
            .bytes(Duration::from_secs(5), b"on\r")
            .bytes(Duration::from_secs(5), b"\x04")
    };
    let refused = |message: Option<&str>| message.is_none().then_some(Trouble::Refused);
    let (plain, all, _) = wired(errors(), term(), refused);
    let (lines, asked, heard) = wired(errors(), term(), |_| None);
    assert_eq!((&lines, &asked), (&plain, &all));
    assert!(lines.iter().any(|l| l.contains("HTTP 429: pay")));
    assert_eq!(heard, "+ all - + all new - + all -");
}

/// Nobody tells the socket that the conversation is another one now.
#[test]
fn a_changed_conversation_is_told_anew() {
    let sec = Duration::from_secs(1);
    let run = |line: &str, replies: &[&str]| {
        let term = ScriptTerm::new(80, 40)
            .typed(MS, "one\r")
            .bytes(sec, b"two\r")
            .bytes(sec, line.as_bytes())
            .bytes(sec, b"\r")
            // (To rewind puts the message back into the input.)
            .bytes(sec, b"\x15three\r")
            .bytes(sec, b"\x04");
        let answers = replies.iter().map(|r| text(r)).collect();
        let (_, asked, heard) = wired(answers, term, |_| None);
        (asked.last().unwrap().users.clone(), heard)
    };
    let three = ["a", "b", "c"];
    let (users, heard) = run("/help", &three);
    assert_eq!(heard, "+ all new new -");
    assert_eq!(users, ["one", "two", "three"]);
    let (users, heard) = run("/rewind 2", &three);
    assert_eq!(heard, "+ all new - + all -");
    assert_eq!(users, ["one", "three"]);
    let (users, heard) = run("/rewind 1", &three);
    assert_eq!(heard, "+ all new - + all -");
    assert_eq!(users, ["three"]);
    for change in ["/effort high", "/model gpt-7"] {
        let (users, heard) = run(change, &three);
        assert_eq!(heard, "+ all new - + all -", "{change}");
        assert_eq!(users, ["one", "two", "three"]);
    }
    let (users, heard) = run("/clear", &three);
    assert_eq!(heard, "+ all new - + all -");
    assert_eq!(users, ["three"]);
    // (To ask for the summary is only one more message.)
    let (users, heard) = run("/compact", &["a", "b", "sum", "c"]);
    assert_eq!(heard, "+ all new new - + all -");
    assert!(users[0].ends_with("sum") && users[1..] == ["three"]);
}

/// To stop a reply is to close the socket; one between tools stays.
#[test]
fn a_cancelled_reply_closes_the_socket() {
    let long = "a b c d ".repeat(20);
    let term = ScriptTerm::new(60, 20)
        .bytes(MS, format!("{long}\r").as_bytes())
        .bytes(20 * MS, b"\x1b")
        .bytes(Duration::from_secs(1), b"again\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let (lines, _, heard) = wired(Vec::new(), term, |_| None);
    assert_eq!(heard, "+ all - + all -", "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("cancelled")), "{lines:?}");

    let term = ScriptTerm::new(60, 20)
        .typed(MS, "count\r")
        .bytes(Duration::from_secs(1), b"\x1b")
        .bytes(Duration::from_secs(1), b"again\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let slow = calls(&[r#"{"to":500}"#]);
    let (_, asked, heard) = wired(vec![slow, text("ok")], term, |_| None);
    assert_eq!(heard, "+ all new -");
    assert_eq!(asked[1].users, ["count", "again"]);
}

/// Who answers late finds the socket closed, and it was not kept for them.
#[test]
fn an_idle_socket_is_closed() {
    let after = |secs: u64| {
        let term = ScriptTerm::new(60, 20)
            .typed(MS, "one\r")
            .bytes(Duration::from_secs(secs), b"two\r")
            .bytes(Duration::from_secs(1), b"\x04");
        wired(Vec::new(), term, |_| None).2
    };
    assert_eq!(after(20), "+ all new -");
    assert_eq!(after(30), "+ all - + all -");
}
