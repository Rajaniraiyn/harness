//! A `World`: one generated session run under `rt::sim` against the real
//! `app::run`, then the oracles.

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rt::sim::{Policy, Sim, TraceEvent};

use crate::conn::SimConn;
use crate::fs::SimFs;
use crate::notify::Notify;
use crate::oracle;
use crate::rng::Rng;
use crate::scenario::Session;
use crate::terminal::{SimTerminal, TermHandle};
use crate::tool::SimTool;
use crate::transport::{Exchange, SimTransport, provider};
use crate::typist::{self, Observe, TypistStats};

/// What one run produced.
#[derive(Debug, Clone)]
pub struct Report {
    /// The seed.
    pub seed: u64,
    /// Violated properties (empty = pass).
    pub failures: Vec<String>,
    /// The scheduler trace hash.
    pub trace_hash: u64,
    /// Trace steps.
    pub steps: u64,
    /// Virtual time at the end.
    pub virtual_time: Duration,
    /// The final transcript (scrollback + screen).
    pub transcript: Vec<String>,
    /// A dump of the final screen.
    pub dump: String,
    /// Trace events (when recording).
    pub trace: Vec<TraceEvent>,
    /// Output writes, escaped (when recording).
    pub output: Vec<String>,
    /// The session description.
    pub session: String,
    /// Exchanges as the server saw them (when recording).
    pub exchanges: String,
    /// The screen saw frames painted for a stale size (transcript checks
    /// were relaxed to "never too often").
    pub stale: bool,
}

/// The message of a caught panic.
pub fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic".into()
    }
}

/// The capabilities of one world, before the app takes them.
#[derive(Debug)]
pub struct Parts {
    /// The terminal for the app.
    pub term: SimTerminal,
    /// The world's handle on it.
    pub handle: TermHandle,
    /// Files.
    pub fs: SimFs,
    /// The scripted server.
    pub server: SimTransport,
    /// A client on it.
    pub client: net::Client,
    /// The change signal.
    pub notify: Arc<Notify>,
}

/// Build the world for `session`.
pub fn build(session: &Session) -> Parts {
    let seed = session.seed;
    let notify = Notify::new();
    let (term, handle) =
        SimTerminal::new(session.term, Rng::derive(seed, "term"), Arc::clone(&notify));
    let fs = SimFs::new(Rng::derive(seed, "fs"), session.fs);
    let cwd = Path::new(session.cwd);
    if session.files > 0 {
        fs.repo(cwd, session.files, &mut Rng::derive(seed, "repo"));
    } else {
        fs.mkdir(cwd);
    }
    fs.mkdir("/home/sim/.local/state/harness");
    let server = SimTransport::new(
        Rng::derive(seed, "server"),
        session.server,
        Arc::clone(&notify),
    );
    for (i, s) in &session.fixed {
        server.log().fix(*i, s.clone());
    }
    let idle = session.idle_timeout;
    let client = server.client(|o| match idle {
        Some(d) => o.idle_timeout(d),
        None => o,
    });
    Parts {
        term,
        handle,
        fs,
        server,
        client,
        notify,
    }
}

fn env(session: &Session) -> os::Env {
    os::Env {
        cwd: session.cwd.into(),
        term: Some("xterm-256color".into()),
        state_dir: Some("/home/sim/.local/state/harness".into()),
        no_color: None,
    }
}

fn config(session: &Session) -> hub::Config {
    hub::Config {
        providers: vec![Arc::new(provider(true)), Arc::new(provider(false))],
        model: Some(session.model.clone()),
        system: "Be a simulation.".into(),
        compact: 0,
    }
}

/// Run one session.
#[expect(clippy::too_many_lines, reason = "one world, from end to end")]
pub fn run_session(session: &Session, record: bool) -> Report {
    let seed = session.seed;
    let parts = build(session);
    let Parts {
        term,
        handle,
        fs,
        server,
        client,
        notify,
    } = parts;
    if record {
        handle.record_output();
    }
    let log = server.log();
    let sim = Sim::new(seed)
        .policy(Policy::Random)
        .record(record)
        .time_limit(Duration::from_hours(24));
    let exited = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(Mutex::new(TypistStats::default()));
    let obs = Observe {
        term: handle.clone(),
        server: Some(log.clone()),
        exited: Arc::clone(&exited),
        stats: Arc::clone(&stats),
    };
    let script = session.script.clone();
    let (pace, faults) = (session.pace, session.typist);
    let config = config(session);
    let tools = log.clone();
    let prepare = move |_: Arc<proto::Open>| {
        Ok(hub::Setup {
            config: config.clone(),
            tools: vec![Box::new(SimTool { log: tools.clone() })],
        })
    };
    let env = env(session);
    let keep = env.state_dir.as_ref().map(|dir| hub::Keep {
        store: store::Store::new(Arc::new(store::testing::Memory::default())),
        history: dir.join("history"),
        clock: || rt::now().since_origin(),
    });
    let hub = hub::Hub::new(client, Arc::new(fs), false, keep, Box::new(prepare));
    let (ours, theirs) = proto::pipe();
    let conn = |pipe, name: &str| Box::new(SimConn::new(pipe, Rng::derive(seed, name)));
    let theirs = conn(theirs, "hub");
    let caps = app::Caps {
        term: Box::new(term),
        env,
        hub: conn(ours, "front"),
        open: proto::Open {
            version: proto::VERSION,
            cwd: session.cwd.to_owned(),
            env: Vec::new(),
        },
    };
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            let typist = rt::spawn(typist::run(
                script,
                obs,
                Rng::derive(seed, "typist"),
                pace,
                faults,
            ));
            hub.attach(theirs);
            let res = app::run(caps, None).await;
            exited.store(true, Ordering::Release);
            notify.bump();
            // Let servers observe the cancels of a closing client.
            rt::sleep(Duration::from_millis(200)).await;
            typist.abort();
            res
        })
    }));
    let exit: Result<u8, String> = match result {
        Ok(Ok(code)) => Ok(code),
        Ok(Err(e)) => Err(format!("io error: {e}")),
        Err(p) => Err(format!("panic: {}", panic_message(&*p))),
    };
    let screen = handle.screen();
    let snapshot = handle.snapshot();
    let tstats = handle.stats();
    let ty = crate::lock(&stats).clone();
    let exchanges = log.exchanges();
    let tools = log.tools();
    let panicked = sim.panicked();
    let failures = oracle::check(&oracle::Outcome {
        session,
        exit: &exit,
        screen: &screen,
        snapshot: snapshot.as_ref(),
        term: &tstats,
        typist: &ty,
        exchanges: &exchanges,
        tools: &tools,
        panicked: &panicked,
    });
    let trace = sim.trace();
    let text = |of: &dyn Fn() -> String| if record { of() } else { String::new() };
    Report {
        seed,
        failures,
        trace_hash: trace.hash(),
        steps: trace.steps(),
        virtual_time: sim.now().since_origin(),
        transcript: screen.transcript(),
        dump: oracle::dump(&screen),
        trace: if record {
            trace.events().to_vec()
        } else {
            Vec::new()
        },
        output: handle.output_log(),
        session: text(&|| describe(session, &ty)),
        stale: tstats.stale_writes > 0,
        exchanges: text(&|| describe_exchanges(&exchanges)),
    }
}

/// The exchanges, their bodies as text.
fn describe_exchanges(exchanges: &[Exchange]) -> String {
    let one = |e: &Exchange| {
        let body = String::from_utf8_lossy(&e.body);
        let e = Exchange {
            body: Arc::from([]),
            ..e.clone()
        };
        format!("{e:#?}\n{body}\n")
    };
    exchanges.iter().map(one).collect::<Vec<_>>().concat()
}

fn describe(s: &Session, ty: &TypistStats) -> String {
    format!(
        "flavor={:?} term={:?} pace={:?} faults={:?} fs={:?} server={:?} files={} idle={:?} fixed={:?}\nturns={:#?}\nscript={:#?}\ntypist={ty:?}",
        s.flavor,
        s.term,
        s.pace,
        s.typist,
        s.fs,
        s.server,
        s.files,
        s.idle_timeout,
        s.fixed,
        s.turns,
        s.script
    )
}
