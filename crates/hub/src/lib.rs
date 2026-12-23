//! The shared core: every conversation, the network and the tools, for any
//! number of front ends.
//!
//! A front end connects over a byte stream ([`os::Conn`]) and speaks
//! [`proto`]. Each session is a task: it owns the conversation and its log
//! and serves whoever watches it. Sessions share one HTTP client, and so its
//! connections and caches.
//!
//! The same hub runs in a process of its own ([`Hub::serve`]: many
//! terminals, sessions that go on without one) or inside a front end's
//! ([`Hub::attach`] on a [`proto::pipe`]).
#![forbid(unsafe_code)]

mod chat;
mod command;
mod discover;
mod host;
mod keep;
mod log;
mod mention;
mod models;
mod recall;
mod session;
mod sub;

use std::fmt;
use std::future::{Future as _, poll_fn};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use proto::{Ask, Choice, Link, Open, SessionId, Tell};
use rt::sync::AtomicWaker;

use mention::Place;
use recall::Recall;
use session::Viewer;

pub use chat::Config;
pub use discover::{Repo, discover};
pub use keep::Keep;

/// How long a hub stays when nobody is connected and nothing runs.
pub const IDLE: Duration = Duration::from_secs(10);
/// How long a new connection may take to say what it wants.
const GREETING: Duration = Duration::from_secs(10);

/// Saved sessions in a list: of the same place, and of others.
const SAVED: usize = 20;

/// What a session runs on.
pub struct Setup {
    /// Who answers.
    pub config: Config,
    /// What the model may do.
    pub tools: Vec<Box<dyn agent::Tool>>,
}

impl fmt::Debug for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Setup")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Makes a session's [`Setup`] from what its front end said of its place;
/// or says what is missing.
pub type Prepare = Box<dyn Fn(Open) -> Result<Setup, String> + Send + Sync>;

/// A session, as the others see it.
struct Entry {
    id: SessionId,
    cwd: String,
    title: String,
    busy: bool,
    viewers: u64,
    /// What it is called on disk.
    saved: Option<store::Id>,
    /// New viewers, for its task to take.
    mail: Vec<Viewer>,
    waker: Option<Waker>,
}

/// How to choose it, by that name.
fn choice(name: String, title: &str, cwd: &str, state: &str) -> Choice {
    let title = match title {
        "" => "(nothing said yet)",
        title => title,
    };
    // (Where it is too long, its start goes.)
    Choice::new(name, title).detail(format!("{cwd} \u{b7} {state}"))
}

#[derive(Default)]
struct State {
    /// The oldest first; there are never many.
    sessions: Vec<Entry>,
    next: u64,
    /// Connections that did not say yet what they want.
    greeting: usize,
    /// Where sessions run.
    places: Vec<Weak<Place>>,
}

impl State {
    fn session(&mut self, id: SessionId) -> Option<&mut Entry> {
        self.sessions.iter_mut().find(|e| e.id == id)
    }

    /// Where session `id` runs.
    fn cwd(&self, id: SessionId) -> Option<&str> {
        let session = self.sessions.iter().find(|e| e.id == id);
        session.map(|e| &*e.cwd)
    }

    fn is_idle(&self) -> bool {
        let idle = |e: &Entry| !e.busy && e.viewers == 0 && e.mail.is_empty();
        self.greeting == 0 && self.sessions.iter().all(idle)
    }
}

struct Shared {
    prepare: Prepare,
    client: net::Client,
    fs: Arc<dyn os::Fs>,
    background: bool,
    keep: Option<Keep>,
    recall: Option<Arc<Recall>>,
    state: Mutex<State>,
    /// [`Hub::serve`]'s, which waits for nobody to be left.
    waker: AtomicWaker,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // (Nothing panics half way through a change.)
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the state, and have the hub look at it.
    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let r = change(&mut self.lock());
        self.waker.wake();
        r
    }

    /// The new viewers of session `id`, whose task `waker` wakes.
    fn mail(&self, id: SessionId, waker: &Waker) -> Vec<Viewer> {
        self.lock().session(id).map_or_else(Vec::new, |e| {
            if !e.waker.as_ref().is_some_and(|w| w.will_wake(waker)) {
                e.waker = Some(waker.clone());
            }
            std::mem::take(&mut e.mail)
        })
    }

    /// Say what session `id` is up to; `change` returns whether it ends. It
    /// does if it is not on the list any more: the hub is closing.
    fn publish(&self, id: SessionId, change: impl FnOnce(&mut Entry) -> bool) -> bool {
        let mut state = self.lock();
        let Some(entry) = state.session(id) else {
            return true;
        };
        let before = (entry.busy, entry.viewers);
        let ends = change(entry);
        let changed = before != (entry.busy, entry.viewers);
        if ends {
            // Nobody finds it from here on.
            if let Some(at) = state.sessions.iter().position(|e| e.id == id) {
                state.sessions.remove(at);
            }
        }
        drop(state);
        if ends || changed {
            self.waker.wake();
        }
        ends
    }

    fn title(&self, id: SessionId) -> String {
        let mut state = self.lock();
        state
            .session(id)
            .map_or_else(String::new, |e| e.title.clone())
    }

    /// The session that runs under this name: its number, or the one on
    /// disk.
    fn running(&self, name: &str) -> Option<SessionId> {
        let id = name.parse().ok();
        let state = self.lock();
        let by_number = state.sessions.iter().find(|e| Some(e.id) == id);
        let named = |id: store::Id| id.short() == name || id.to_string() == name;
        let by_name = || state.sessions.iter().find(|e| e.saved.is_some_and(named));
        by_number.or_else(by_name).map(|e| e.id)
    }

    /// The place at `cwd`, which all sessions there share.
    fn place(&self, cwd: &str) -> Arc<Place> {
        let mut state = self.lock();
        state.places.retain(|p| p.strong_count() > 0);
        let mut places = state.places.iter().filter_map(Weak::upgrade);
        if let Some(place) = places.find(|p| p.cwd == Path::new(cwd)) {
            return place;
        }
        let place = Arc::new(Place::new(Arc::clone(&self.fs), cwd.into()));
        state.places.push(Arc::downgrade(&place));
        place
    }

    /// `viewer` watches session `id` from now on. (If that just ended, its
    /// link closes.)
    fn hand(&self, id: SessionId, viewer: Viewer) {
        let waker = self.update(|state| {
            let entry = state.session(id)?;
            entry.mail.push(viewer);
            entry.waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Every session but `id`: those of its place first, the newest first.
    fn sessions(&self, id: SessionId) -> Vec<Choice> {
        let state = self.lock();
        let cwd = state.cwd(id);
        let place = cwd.unwrap_or_default().to_owned();
        let running: Vec<_> = state.sessions.iter().filter_map(|e| e.saved).collect();
        let mut list = Vec::new();
        for here in [true, false] {
            for e in state.sessions.iter().rev() {
                if e.id != id && (Some(&*e.cwd) == cwd) == here {
                    let state = match (e.busy, e.viewers) {
                        (true, 0) => "running in the background",
                        (true, _) => "running",
                        (false, 0) => "done",
                        (false, _) => "open elsewhere",
                    };
                    list.push(choice(e.id.to_string(), &e.title, &e.cwd, state));
                }
            }
        }
        drop(state);
        list.extend(self.saved(&place, &running));
        list
    }

    /// Those only on disk, the same way.
    fn saved(&self, place: &str, running: &[store::Id]) -> Vec<Choice> {
        let Some(Keep { store, clock, .. }) = &self.keep else {
            return Vec::new();
        };
        let now = clock();
        // (What cannot be read is not there to go on with.)
        let mut saved = store.recent(Some(place), SAVED).unwrap_or_default();
        if self.background {
            let others = store.recent(None, SAVED).unwrap_or_default();
            saved.extend(others.into_iter().filter(|s| s.cwd != place));
        }
        // (One without a title was given up before anything was said.)
        saved.retain(|s| s.title.is_some() && !running.contains(&s.id));
        let about = |s: &store::Saved| {
            let ago = command::ago(now.saturating_sub(s.changed).as_secs());
            let title = s.title.as_deref().unwrap_or_default();
            choice(s.id.short(), title, &s.cwd, &ago)
        };
        saved.iter().map(about).collect()
    }

    /// How many sessions in the place of `id` nobody watches.
    fn left(&self, id: SessionId) -> u64 {
        let state = self.lock();
        let cwd = state.cwd(id);
        let left = |e: &&Entry| e.id != id && e.viewers == 0 && Some(&*e.cwd) == cwd;
        state.sessions.iter().filter(left).count() as u64
    }
}

/// Hosts the sessions. See the crate docs.
#[derive(Clone)]
pub struct Hub(Arc<Shared>);

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("sessions", &self.0.lock().sessions.len())
            .finish_non_exhaustive()
    }
}

impl Hub {
    /// Sessions get what `prepare` makes for them and share `client`. With
    /// `background` they go on when nobody watches.
    /// Conversations are written down where `keep` says; `fs` has the files
    /// they are about.
    pub fn new(
        client: net::Client,
        fs: Arc<dyn os::Fs>,
        background: bool,
        keep: Option<Keep>,
        prepare: Prepare,
    ) -> Self {
        let recall = keep.as_ref().map(|k| k.history.clone());
        Self(Arc::new(Shared {
            prepare,
            client,
            recall: recall.map(|path| Arc::new(Recall::new(Arc::clone(&fs), path))),
            fs,
            background,
            keep,
            state: Mutex::default(),
            waker: AtomicWaker::new(),
        }))
    }

    /// Serve a front end at the other end of `conn`.
    pub fn attach(&self, conn: Box<dyn os::Conn>) {
        let shared = Arc::clone(&self.0);
        shared.update(|s| s.greeting += 1);
        drop(rt::spawn(greet(shared, Link::new(conn))));
    }

    /// Serve everybody who connects, until nobody has been connected and
    /// nothing has run for `idle`.
    ///
    /// # Errors
    /// `listener` failed.
    pub async fn serve(
        &self,
        mut listener: Box<dyn os::Listener>,
        idle: Duration,
    ) -> io::Result<()> {
        let mut leave: Option<rt::Sleep> = None;
        poll_fn(|cx| -> Poll<io::Result<()>> {
            loop {
                if let Poll::Ready(conn) = listener.poll_accept(cx) {
                    self.attach(conn?);
                    continue;
                }
                // (Before the look: a change after it wakes us.)
                self.0.waker.register(cx.waker());
                if !self.0.lock().is_idle() {
                    leave = None;
                    return Poll::Pending;
                }
                let sleep = leave.get_or_insert_with(|| rt::sleep(idle));
                std::task::ready!(std::pin::Pin::new(sleep).poll(cx));
                leave = None;
                match listener.close() {
                    Some(conn) => self.attach(conn),
                    None => return Poll::Ready(Ok(())),
                }
            }
        })
        .await?;
        // Off the list, they end.
        let sessions = std::mem::take(&mut self.0.lock().sessions);
        let wakers = sessions.into_iter().filter_map(|e| e.waker);
        wakers.for_each(Waker::wake);
        Ok(())
    }
}

/// Hear what a new connection wants, and begin its session.
async fn greet(shared: Arc<Shared>, mut link: Link) {
    let first = rt::timeout(GREETING, poll_fn(|cx| link.poll_next::<Ask>(cx))).await;
    let begun = match first {
        Ok(Ok(Some(Ask::Open { open }))) if open.version == proto::VERSION => {
            let open = Arc::new(open);
            (shared.prepare)((*open).clone()).map(|setup| (open, setup))
        }
        Ok(Ok(Some(Ask::Open { .. }))) => Err("another version of harness is running".to_owned()),
        Ok(Ok(Some(_))) => Err("the session has to be opened first".to_owned()),
        _ => {
            shared.update(|s| s.greeting -= 1);
            return;
        }
    };
    let (open, setup) = match begun {
        Ok(begun) => begun,
        Err(why) => {
            link.send(&Tell::Note {
                text: why,
                failed: true,
            });
            let _ = rt::timeout(GREETING, poll_fn(|cx| link.poll_flush(cx))).await;
            shared.update(|s| s.greeting -= 1);
            return;
        }
    };
    let mut chat = converse(&shared, &open, setup);
    chat.keeper = shared.keep.clone().map(|k| keep::Keeper::new(k, &open.cwd));
    shared.update(|s| s.greeting -= 1);
    let past = session::Past {
        chat,
        log: log::Log::default(),
        from: None,
    };
    begin(shared, open, String::new(), past, Viewer::new(link)).await;
}

/// A new conversation on that.
fn converse(shared: &Arc<Shared>, open: &Arc<Open>, setup: Setup) -> chat::Chat {
    let subs: sub::Tools = {
        let (shared, open) = (Arc::clone(shared), Arc::clone(open));
        Arc::new(move || (shared.prepare)((*open).clone()).map(|setup| setup.tools))
    };
    let client = shared.client.clone();
    chat::Chat::new(setup.config, client, setup.tools, Some(subs))
}

/// What a saved session goes on with, for whoever has `open`.
fn resume(
    shared: &Arc<Shared>,
    open: &Open,
    loaded: keep::Loaded,
) -> Result<(Arc<Open>, String, session::Past), String> {
    if !shared.background && loaded.cwd != open.cwd {
        return Err(format!("that session is in {}: go on there", loaded.cwd));
    }
    let open = Open {
        cwd: loaded.cwd.clone(),
        ..open.clone()
    };
    let setup = (shared.prepare)(open.clone())?;
    let open = Arc::new(open);
    let mut chat = converse(shared, &open, setup);
    let mut log = log::Log::default();
    let events = loaded.events(|name, input| chat.title(name, input));
    for event in events {
        log.push(event);
    }
    let title = loaded.title.clone();
    chat.resume(loaded)?;
    let past = session::Past {
        chat,
        log,
        from: None,
    };
    Ok((open, title, past))
}

/// Run a session that begins with this past, for `viewer`.
async fn begin(
    shared: Arc<Shared>,
    open: Arc<Open>,
    title: String,
    past: session::Past,
    viewer: Viewer,
) {
    let id = shared.update(|s| {
        s.next += 1;
        let id = SessionId(s.next);
        let entry = Entry {
            id,
            cwd: open.cwd.clone(),
            title,
            busy: false,
            viewers: 1,
            saved: past.chat.saved(),
            mail: Vec::new(),
            waker: None,
        };
        s.sessions.push(entry);
        id
    });
    let session = session::Session::new(id, open, Arc::clone(&shared), past, viewer);
    session.run().await;
}
