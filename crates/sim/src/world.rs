//! A `World`: one generated session run under `rt::sim` against an app
//! (the real `app::run`, or the mini REPL), then the oracles.

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rt::sim::{Policy, Sim, TraceEvent};

use crate::fs::SimFs;
use crate::notify::Notify;
use crate::oracle;
use crate::rng::Rng;
use crate::scenario::{self, Session};
use crate::terminal::{SimTerminal, TermHandle};
use crate::transport::SimTransport;
use crate::typist::{self, Observe, TypistStats};

/// Which program the world runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Target {
    /// `app::run`.
    App,
    /// [`crate::mini`], the world's self-test.
    Mini,
}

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

/// The URL the world's server answers.
pub const ENDPOINT: &str = "http://sim.test/v1/chat/completions";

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

/// Run `seed` against `target`.
pub fn run(target: Target, seed: u64, record: bool) -> Report {
    run_session(target, &scenario::generate(seed), record)
}

/// Run one session against `target`.
pub fn run_session(target: Target, session: &Session, record: bool) -> Report {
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
        .time_limit(Duration::from_hours(4));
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
    let fs_arc: Arc<dyn os::Fs> = Arc::new(fs);
    let cwd = session.cwd;
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            let typist = rt::spawn(typist::run(
                script,
                obs,
                Rng::derive(seed, "typist"),
                pace,
                faults,
            ));
            let res = run_target(target, Box::new(term), fs_arc, client, cwd).await;
            exited.store(true, Ordering::Release);
            notify.bump();
            // Let servers observe the cancels of a closing client.
            rt::sleep(Duration::from_millis(200)).await;
            typist.abort();
            res
        })
    }));
    let exit: Result<i32, String> = match result {
        Ok(Ok(code)) => Ok(code),
        Ok(Err(e)) => Err(format!("io error: {e}")),
        Err(p) => Err(format!("panic: {}", panic_message(&*p))),
    };
    let screen = handle.screen();
    let snapshot = handle.snapshot();
    let tstats = handle.stats();
    let ty = stats.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let exchanges = log.exchanges();
    let panicked = sim.panicked();
    let failures = oracle::check(&oracle::Outcome {
        session,
        exit: &exit,
        screen: &screen,
        snapshot: snapshot.as_ref(),
        term: &tstats,
        typist: &ty,
        exchanges: &exchanges,
        panicked: &panicked,
    });
    let trace = sim.trace();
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
        session: if record {
            describe(session, &ty)
        } else {
            String::new()
        },
        stale: tstats.stale_writes > 0,
        exchanges: if record {
            format!("{exchanges:#?}")
        } else {
            String::new()
        },
    }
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

async fn run_target(
    target: Target,
    term: Box<dyn os::Terminal>,
    fs: Arc<dyn os::Fs>,
    client: net::Client,
    cwd: &str,
) -> std::io::Result<i32> {
    match target {
        Target::Mini => {
            crate::mini::run(
                crate::mini::MiniCaps {
                    term,
                    fs,
                    cwd: cwd.into(),
                    net: client,
                },
                crate::mini::MiniConfig {
                    url: ENDPOINT.into(),
                    model: "sim-model".into(),
                },
            )
            .await
        }
        Target::App => crate::app_target::run(term, fs, client, cwd).await,
    }
}
