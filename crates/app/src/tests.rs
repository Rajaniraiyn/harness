//! End-to-end: `run` under `rt::sim` with a scripted terminal over a
//! `screen::Screen`, an in-memory filesystem and a scripted HTTP server.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use net::transport::{BoxFuture, ChunkSender, Head, Prepared, Transport, WsTransport};
use net::{HeaderMap, NetError, StatusCode};
use os::{Size, TermEvent};
use rt::sim::Sim;

use crate::testing::{MemFs, ScriptTerm, Seen};
use crate::{AgentConfig, Caps, Config, run};

const MS: Duration = Duration::from_millis(1);

/// Exchanges the client started, for the test's server task to answer.
#[derive(Default)]
struct Server {
    started: Mutex<VecDeque<(Prepared, ChunkSender)>>,
}

impl Transport for Server {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        self.started.lock().unwrap().push_back((req, tx));
        Ok(())
    }

    fn connect_ws(
        &self,
        _req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        Box::pin(async { Err(NetError::Unsupported("test websockets")) })
    }
}

impl Server {
    async fn accept(&self) -> (Prepared, ChunkSender) {
        loop {
            if let Some(x) = self.started.lock().unwrap().pop_front() {
                return x;
            }
            rt::sleep(MS).await;
        }
    }
}

fn client(server: &Arc<Server>) -> net::Client {
    net::Client::builder()
        .transport(Arc::clone(server) as Arc<dyn Transport>)
        .build()
        .unwrap()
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
    status: i32,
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
    let caps = Caps {
        term: Box::new(term),
        fs: Arc::clone(&fs) as Arc<dyn os::Fs>,
        env: env(),
        net: client(server),
    };
    let sim = Sim::new(seed).time_limit(Duration::from_secs(3600));
    let status = sim.block_on(run(caps, config)).unwrap();
    assert!(sim.panicked().is_empty(), "a task panicked");
    Ran {
        status,
        seen: record,
        fs,
    }
}

fn echo() -> Config {
    Config::default()
}

#[test]
fn echo_reply_streams_above_the_prompt() {
    for seed in 0..8 {
        let term = ScriptTerm::new(60, 12)
            .typed(5 * MS, "hello big world")
            .bytes(5 * MS, b"\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let fs = Arc::new(MemFs::new());
        let r = session(seed, term, Arc::clone(&fs), &Arc::default(), echo());
        assert_eq!(r.status, 0);
        let banner = r.line_index("harness \u{b7} echo");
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
            s.bytes.ends_with(&s.modes.restore),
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
    let r = session(3, term, Arc::new(MemFs::new()), &Arc::default(), echo());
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
    let r = session(1, term, fs, &Arc::default(), echo());
    assert!(
        r.lines().iter().any(|l| l == "from last time"),
        "{:?}",
        r.lines()
    );
}

#[test]
fn no_history_file_when_disabled() {
    let fs = Arc::new(MemFs::new());
    let term = ScriptTerm::new(40, 8)
        .typed(MS, "x\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let config = Config {
        history_file: false,
        ..Config::default()
    };
    let r = session(2, term, fs, &Arc::default(), config);
    assert!(r.fs.get("/state/harness/history").is_none());
}

#[test]
fn first_message_and_typing_during_the_reply() {
    let long = "one two three four five six seven eight nine ten";
    let term = ScriptTerm::new(50, 10)
        .typed(3 * MS, "abc")
        .bytes(Duration::from_secs(2), b"\x04");
    let config = Config {
        first_message: Some(long.into()),
        ..Config::default()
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
    let r = session(4, term, Arc::new(MemFs::new()), &Arc::default(), echo());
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
        .typed(MS, "/model x\r")
        .typed(MS, "/nope\r")
        .typed(MS, "/exit\r");
    let r = session(5, term, Arc::new(MemFs::new()), &Arc::default(), echo());
    assert_eq!(r.status, 0);
    assert!(r.has("/model <name>"), "{:?}", r.lines());
    assert!(r.has("the echo agent has no models"));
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
    let r = session(6, term, Arc::new(MemFs::new()), &Arc::default(), echo());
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
        let r = session(seed, term, repo(), &Arc::default(), echo());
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
    let r = session(7, term, repo(), &Arc::default(), echo());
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
    let r = session(8, term, Arc::new(MemFs::new()), &Arc::default(), echo());
    assert_eq!(r.status, 0);
    if !cfg!(windows) {
        assert_eq!(r.seen.lock().unwrap().suspends, 1);
    }
    assert!(r.has("long enough"), "{:?}", r.lines());
}

const SSE: &[&[u8]] = &[
    b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\nda",
    b"ta: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
    b"\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo there\"}}]}\n\ndata: [DONE]\n\n",
];

fn endpoint() -> Config {
    Config {
        agent: AgentConfig::Endpoint {
            url: "http://sim.test/v1".into(),
            model: "m1".into(),
            api_key: Some("k".into()),
        },
        ..Config::default()
    }
}

/// The server task: answer `n` exchanges with the SSE body; returns the bodies sent.
fn serve(server: &Arc<Server>, n: usize, seen: Arc<Mutex<Vec<(String, String)>>>) {
    let server = Arc::clone(server);
    drop(rt::spawn(async move {
        for _ in 0..n {
            let (req, tx) = server.accept().await;
            let body =
                String::from_utf8_lossy(req.body.as_deref().unwrap_or_default()).into_owned();
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            seen.lock().unwrap().push((body, auth));
            tx.respond(Head::with_status(StatusCode::OK, HeaderMap::new(), None));
            for chunk in SSE {
                rt::sleep(10 * MS).await;
                tx.push(bytes::Bytes::from_static(chunk));
            }
            tx.close();
        }
    }));
}

#[test]
fn endpoint_streams_sse_and_keeps_the_conversation() {
    for seed in 0..4 {
        let server = Arc::new(Server::default());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let term = ScriptTerm::new(60, 12)
            .typed(MS, "hi\r")
            .typed(Duration::from_secs(1), "again\r")
            .bytes(Duration::from_secs(1), b"\x04");
        let seen = term.seen();
        let caps = Caps {
            term: Box::new(term),
            fs: Arc::new(MemFs::new()),
            env: env(),
            net: client(&server),
        };
        let sim = Sim::new(seed);
        let status = sim
            .block_on({
                let server = Arc::clone(&server);
                let sent = Arc::clone(&sent);
                async move {
                    serve(&server, 2, sent);
                    run(caps, endpoint()).await
                }
            })
            .unwrap();
        assert_eq!(status, 0);
        let lines = seen.lock().unwrap().screen.transcript();
        assert_eq!(
            lines.iter().filter(|l| *l == "Hello there").count(),
            2,
            "{lines:?}"
        );
        let sent = sent.lock().unwrap();
        assert_eq!(sent[0].1, "Bearer k");
        assert!(
            sent[0].0.contains("\"model\":\"m1\",\"stream\":true"),
            "{}",
            sent[0].0
        );
        assert!(
            sent[1].0.contains(
                "[{\"role\":\"user\",\"content\":\"hi\"},{\"role\":\"assistant\",\"content\":\"Hello there\"},{\"role\":\"user\",\"content\":\"again\"}]"
            ),
            "{}",
            sent[1].0
        );
    }
}

#[test]
fn endpoint_errors_are_shown() {
    let server = Arc::new(Server::default());
    let term = ScriptTerm::new(60, 12)
        .typed(MS, "hi\r")
        .bytes(Duration::from_secs(1), b"\x04");
    let seen = term.seen();
    let caps = Caps {
        term: Box::new(term),
        fs: Arc::new(MemFs::new()),
        env: env(),
        net: client(&server),
    };
    let sim = Sim::new(9);
    sim.block_on({
        let server = Arc::clone(&server);
        async move {
            drop(rt::spawn(async move {
                let (_req, tx) = server.accept().await;
                tx.respond(Head::with_status(
                    StatusCode::UNAUTHORIZED,
                    HeaderMap::new(),
                    None,
                ));
                tx.push(bytes::Bytes::from_static(
                    b"{\"error\":{\"message\":\"bad key\"}}",
                ));
                tx.close();
            }));
            run(caps, endpoint()).await
        }
    })
    .unwrap();
    let lines = seen.lock().unwrap().screen.transcript();
    assert!(
        lines.iter().any(|l| l.contains("error: bad key")),
        "{lines:?}"
    );
}

#[test]
fn piped_lines_get_plain_replies() {
    let term = ScriptTerm::piped()
        .bytes(MS, b"one two\r\n")
        .bytes(MS, b"\n  \nthree")
        .bytes(MS, b"\x1b[31m\n");
    let seen = term.seen();
    let caps = Caps {
        term: Box::new(term),
        fs: Arc::new(MemFs::new()),
        env: env(),
        net: client(&Arc::default()),
    };
    let status = Sim::new(10).block_on(run(caps, Config::default())).unwrap();
    assert_eq!(status, 0);
    let out = String::from_utf8(seen.lock().unwrap().bytes.clone()).unwrap();
    assert_eq!(out, "one two\nthree[31m\n");
}

#[test]
fn piped_first_message_only() {
    let term = ScriptTerm::piped().bytes(MS, b"never read\n");
    let seen = term.seen();
    let caps = Caps {
        term: Box::new(term),
        fs: Arc::new(MemFs::new()),
        env: env(),
        net: client(&Arc::default()),
    };
    let config = Config {
        first_message: Some(" hi there ".into()),
        ..Config::default()
    };
    assert_eq!(Sim::new(11).block_on(run(caps, config)).unwrap(), 0);
    assert_eq!(seen.lock().unwrap().bytes, b"hi there\n");
}

#[test]
fn piped_exit_and_failures() {
    let server = Arc::new(Server::default());
    let term = ScriptTerm::piped().bytes(MS, b"/nope\n/exit\nnot answered\n");
    let seen = term.seen();
    let caps = Caps {
        term: Box::new(term),
        fs: Arc::new(MemFs::new()),
        env: env(),
        net: client(&server),
    };
    assert_eq!(
        Sim::new(12).block_on(run(caps, Config::default())).unwrap(),
        1
    );
    assert_eq!(
        seen.lock().unwrap().bytes,
        b"error: unknown command /nope\n"
    );
}

#[test]
fn a_message_queued_during_a_reply_never_splits_it() {
    let long = "a b c d e f g h i j k l m n o p";
    let term = ScriptTerm::new(70, 12)
        .typed(MS, long)
        .bytes(MS, b"\r")
        .bytes(60 * MS, b"next\r")
        .bytes(Duration::from_secs(2), b"\x04");
    let r = session(13, term, Arc::new(MemFs::new()), &Arc::default(), echo());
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
