//! `harness`: a small coding agent for the terminal, on each OS's own
//! machinery.
//!
//! The only place that touches the real OS: arguments and environment, the
//! terminal, files, the network stack and the tools are built here and
//! handed on as capabilities.
//!
//! One program, two roles. In a terminal it is a front end ([`app`]) of the
//! user's [hub](mod@::hub), which is this program once more, detached: the first
//! terminal starts it, the others find it, and it leaves by itself. Where
//! that cannot be (and for a single answer on a pipe) the front end has a hub
//! of its own, in the same process.

mod config;
mod edit;
mod shell;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use config::Args;
use edit::Edit;
use shell::Shell;

/// How long a server may be silent before the request is sent again. (One
/// that thinks for long says so, or sends signs of life.)
const SILENCE: Duration = Duration::from_mins(5);
const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));

#[expect(clippy::print_stdout, reason = "help and version are the CLI's output")]
#[expect(clippy::print_stderr, reason = "the CLI reports its own errors")]
#[expect(
    clippy::disallowed_methods,
    reason = "main is where arguments are read"
)]
fn main() -> ExitCode {
    #[cfg(windows)]
    ipc::process::hurry_up();
    let status = match config::args(std::env::args_os().skip(1)) {
        Ok(Args::Print(page)) => {
            print!("{page}");
            Ok(0)
        }
        Ok(Args::Run(prompt)) => run(prompt),
        Ok(Args::Hub) => serve(),
        Err(e) => {
            eprintln!("harness: {e}");
            return ExitCode::from(2);
        }
    };
    ExitCode::from(status.unwrap_or_else(|e| {
        eprintln!("harness: {e}");
        1
    }))
}

/// Be a front end.
fn run(prompt: Option<String>) -> Result<u8, String> {
    let env = term::env();
    // Whatever is missing is better said before anything starts.
    config::config(&variable, String::new())?;
    let term = term::Tty::open().map_err(|e| format!("terminal: {e}"))?;
    let shared = if os::Terminal::is_interactive(&term) {
        shared(&env)
    } else {
        None
    };
    let (conn, open) = match shared {
        Some(shared) => shared,
        // (A single answer leaves nothing behind.)
        None => own(&env, os::Terminal::is_interactive(&term))?,
    };
    let caps = app::Caps {
        term: Box::new(term),
        env,
        hub: conn,
        open,
    };
    rt::run(app::run(caps, prompt)).map_err(|e| e.to_string())
}

type Way = (Box<dyn os::Conn>, proto::Open);

/// The way to the user's hub, started if need be; `None` where that cannot
/// be.
fn shared(env: &os::Env) -> Option<Way> {
    let open = proto::Open {
        cwd: env.cwd.to_str()?.to_owned(),
        env: std::env::vars_os()
            .filter_map(|(name, value)| {
                Some(proto::Var {
                    name: name.into_string().ok()?,
                    value: value.into_string().ok()?,
                })
            })
            .collect(),
    };
    let dir = ipc::directory(env.state_dir.as_deref())?;
    let conn = ipc::connect(&dir, proto::VERSION, config::HUB).ok()?;
    Some((conn, open))
}

/// A hub of our own: its sessions run where we do.
fn own(env: &os::Env, keep: bool) -> Result<Way, String> {
    let system = system(&env.cwd);
    let outputs = outputs(env);
    let hub = hub(env, false, keep, move |_| {
        Ok(hub::Setup {
            config: config::config(&variable, system.clone())?,
            tools: tools(None, outputs.clone()),
        })
    })?;
    let (ours, theirs) = proto::pipe();
    hub.attach(Box::new(theirs));
    let open = proto::Open {
        cwd: env.cwd.to_string_lossy().into_owned(),
        env: Vec::new(),
    };
    Ok((Box::new(ours), open))
}

/// Be the user's hub: each session runs in the place it was opened from.
fn serve() -> Result<u8, String> {
    // Large buffers go back to the system when they are done with, for good.
    // (glibc keeps ever larger ones after the first: a listing of 100,000
    // files would cost 15 MB more from then on.)
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: a setting of the allocator; there are no other threads yet.
    let _ = unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10) };
    let env = term::env();
    let dir = ipc::directory(env.state_dir.as_deref()).ok_or("no place for a socket")?;
    let listener = ipc::inherit(&dir, proto::VERSION);
    let listener = listener.map_err(|e| format!("no socket to serve: {e}"))?;
    let outputs = outputs(&env);
    let hub = hub(&env, true, true, move |open| {
        let var = |name: &str| {
            // (Any case will do on Windows, and nobody else has two of one.)
            let same = |v: &&proto::Var| v.name.eq_ignore_ascii_case(name);
            let found = open.env.iter().find(same);
            found.map(|v| v.value.clone())
        };
        Ok(hub::Setup {
            config: config::config(&var, system(Path::new(&open.cwd)))?,
            tools: tools(Some(open), outputs.clone()),
        })
    })?;
    let served = rt::run(hub.serve(listener, hub::IDLE));
    served.map(|()| 0).map_err(|e| e.to_string())
}

/// What the model may do at `place`, or where this process runs.
fn tools(place: Option<Arc<proto::Open>>, outputs: Option<PathBuf>) -> Vec<Box<dyn agent::Tool>> {
    let edit = Edit(place.clone());
    vec![Box::new(Shell::new(place, outputs)), Box::new(edit)]
}

/// Where output goes that is too long for the model.
///
/// | OS | directory |
/// |----|-----------|
/// | macOS | `harness/output` in the user's temporary directory (private, on disk, in no backup) |
/// | others | `output` in the state directory: `/tmp` is everybody's, and often memory |
fn outputs(env: &os::Env) -> Option<PathBuf> {
    if cfg!(target_vendor = "apple") {
        Some(std::env::temp_dir().join("harness").join("output"))
    } else {
        env.state_dir.as_ref().map(|dir| dir.join("output"))
    }
}

fn hub(
    env: &os::Env,
    background: bool,
    keep: bool,
    prepare: impl Fn(Arc<proto::Open>) -> Result<hub::Setup, String> + Send + Sync + 'static,
) -> Result<hub::Hub, String> {
    let options = net::Client::builder().user_agent(USER_AGENT);
    let mut options = options.idle_timeout(SILENCE);
    if let Some(dir) = &env.state_dir {
        options = options.alt_svc_dir(dir);
    }
    let client = options.build().map_err(|e| format!("network: {e}"))?;
    let dir = env.state_dir.as_deref().filter(|_| keep);
    let keep = dir.map(|dir| hub::Keep {
        store: store::Store::new(Arc::new(store::Os::new(dir))),
        history: dir.join("history"),
        clock: since_epoch,
    });
    let fs = Arc::new(term::RealFs);
    Ok(hub::Hub::new(
        client,
        fs,
        background,
        keep,
        Box::new(prepare),
    ))
}

#[expect(clippy::disallowed_methods, reason = "main is where the clock is read")]
fn since_epoch() -> Duration {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap_or_default()
}

#[expect(
    clippy::disallowed_methods,
    reason = "main is where the environment is read"
)]
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// What the model is told ahead of every conversation, whichever it is:
/// where it is, what is true of this program, and when to stop.
fn system(cwd: &Path) -> String {
    let guide = guide(cwd).map_or_else(String::new, |file| {
        format!(
            " Instructions for working here are in {}: read them first.",
            file.display()
        )
    });
    format!(
        "You are a coding agent in the user's terminal, on {} ({}). The working directory is \
         {}.\n\nYou act through your tools: read, search, edit, build and test with them; calls \
         made together run side by side. `@path` in a message names a file there; look at it when \
         it matters.{guide}\n\nCarry on until what was asked is done and checked. Ask first only \
         where a step is hard to undo or the choice is the user's. Leave changes that are not \
         yours as they are. Then say plainly what you did and what did not work.",
        std::env::consts::OS,
        std::env::consts::ARCH,
        cwd.display(),
    )
}

/// The project's instructions for agents: the nearest there are, up to the
/// top of the repository. (The model reads them itself, if it comes to work.)
fn guide(cwd: &Path) -> Option<PathBuf> {
    let top = cwd.ancestors().find(|d| d.join(".git").exists());
    let inside = |d: &&Path| d.starts_with(top.unwrap_or(cwd));
    cwd.ancestors()
        .take_while(inside)
        .flat_map(|d| ["AGENTS.md", "CLAUDE.md"].map(|name| d.join(name)))
        .find(|file| file.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "real files")]
    fn instructions_are_found_up_to_the_top() {
        let top = std::env::temp_dir().join(format!("harness-guide-{}", std::process::id()));
        let deep = top.join("repo/a/b");
        std::fs::create_dir_all(&deep).expect("a directory");
        std::fs::write(top.join("AGENTS.md"), "").expect("a file");
        std::fs::create_dir(top.join("repo/.git")).expect("a repository");
        assert_eq!(guide(&deep), None, "outside of the repository");
        let file = top.join("repo").join("CLAUDE.md");
        std::fs::write(&file, "").expect("a file");
        assert_eq!(guide(&deep), Some(file.clone()));
        assert!(system(&deep).contains(&*file.to_string_lossy()));
        let file = top.join("repo").join("AGENTS.md");
        std::fs::write(&file, "").expect("a file");
        assert_eq!(guide(&deep), Some(file));
        std::fs::remove_dir_all(&top).expect("cleaned up");
    }
}

/// What Microsoft's runtime calls at the end to free the names of C++ types
/// that somebody asked for. Nobody can in here, but its own version would
/// come with all that spells such names: 4 KB.
#[cfg(all(windows, target_feature = "crt-static"))]
// SAFETY: the runtime's name and signature (a list it owns; empty, for only
// `type_info::name` adds to it).
#[unsafe(no_mangle)]
extern "C" fn __std_type_info_destroy_list(_names: *mut std::ffi::c_void) {}
