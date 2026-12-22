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
mod host;
mod log;
mod models;
mod session;

use std::fmt;
use std::future::{Future as _, poll_fn};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use proto::{Ask, Info, Link, Open, Tell};

pub use chat::Config;

/// How long a hub stays when nobody is connected and nothing runs.
pub const IDLE: Duration = Duration::from_secs(10);
/// How long a new connection may take to say what it wants.
const GREETING: Duration = Duration::from_secs(10);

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
pub type Prepare = Box<dyn Fn(&Open) -> Result<Setup, String> + Send + Sync>;

/// A session, as the others see it.
struct Entry {
    id: u64,
    cwd: String,
    title: String,
    busy: bool,
    viewers: u64,
    /// New viewers, for its task to take.
    mail: Vec<Link>,
    waker: Option<Waker>,
}

#[derive(Default)]
struct State {
    /// The oldest first; there are never many.
    sessions: Vec<Entry>,
    next: u64,
    /// Connections that did not say yet what they want.
    greeting: usize,
    /// The hub is closing.
    over: bool,
    /// [`Hub::serve`]'s.
    waker: Option<Waker>,
}

impl State {
    fn session(&mut self, id: u64) -> Option<&mut Entry> {
        self.sessions.iter_mut().find(|e| e.id == id)
    }

    /// Where session `id` runs.
    fn cwd(&self, id: u64) -> Option<&str> {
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
    background: bool,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // (Nothing panics half way through a change.)
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the state, and have the hub look at it.
    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.lock();
        let r = change(&mut state);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        r
    }

    /// The new viewers of session `id`, whose task `waker` wakes; and
    /// whether the hub is closing.
    fn mail(&self, id: u64, waker: &Waker) -> (Vec<Link>, bool) {
        let mut state = self.lock();
        let over = state.over;
        let mail = state.session(id).map_or_else(Vec::new, |e| {
            if !e.waker.as_ref().is_some_and(|w| w.will_wake(waker)) {
                e.waker = Some(waker.clone());
            }
            std::mem::take(&mut e.mail)
        });
        (mail, over)
    }

    /// Say what session `id` is up to; `change` returns whether it ends.
    fn publish(&self, id: u64, change: impl FnOnce(&mut Entry) -> bool) -> bool {
        let mut state = self.lock();
        let Some(entry) = state.session(id) else {
            return true;
        };
        let before = (entry.busy, entry.viewers);
        let ends = change(entry);
        let changed = before != (entry.busy, entry.viewers);
        if ends {
            // Nobody finds it from here on.
            state.sessions.retain(|e| e.id != id);
        }
        drop(state);
        if ends || changed {
            self.update(|_| ());
        }
        ends
    }

    fn has(&self, id: u64) -> bool {
        self.lock().session(id).is_some()
    }

    /// `link` watches session `id` from now on. (If that just ended, the
    /// link closes.)
    fn hand(&self, id: u64, link: Link) {
        let waker = self.update(|state| {
            let entry = state.session(id)?;
            entry.mail.push(link);
            entry.waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Every session but `id`: those of its place first, the newest first.
    fn sessions(&self, id: u64) -> Vec<Info> {
        let state = self.lock();
        let cwd = state.cwd(id);
        let others = state.sessions.iter().rev().filter(|e| e.id != id);
        let mut list: Vec<(bool, Info)> = others
            .map(|e| {
                let info = Info {
                    session: e.id,
                    cwd: e.cwd.clone(),
                    title: e.title.clone(),
                    busy: e.busy,
                    viewers: e.viewers,
                };
                (Some(&*e.cwd) != cwd, info)
            })
            .collect();
        list.sort_by_key(|(elsewhere, _)| *elsewhere);
        list.into_iter().map(|(_, info)| info).collect()
    }

    /// How many sessions in the place of `id` nobody watches.
    fn left(&self, id: u64) -> u64 {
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
    pub fn new(client: net::Client, background: bool, prepare: Prepare) -> Self {
        Self(Arc::new(Shared {
            prepare,
            client,
            background,
            state: Mutex::default(),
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
                {
                    let mut state = self.0.lock();
                    state.waker = Some(cx.waker().clone());
                    if !state.is_idle() {
                        leave = None;
                        return Poll::Pending;
                    }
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
        let mut state = self.0.lock();
        state.over = true;
        let wakers: Vec<Waker> = state
            .sessions
            .iter_mut()
            .filter_map(|e| e.waker.take())
            .collect();
        drop(state);
        wakers.into_iter().for_each(Waker::wake);
        Ok(())
    }
}

/// Hear what a new connection wants, and begin its session.
async fn greet(shared: Arc<Shared>, mut link: Link) {
    let first = rt::timeout(GREETING, poll_fn(|cx| link.poll_next::<Ask>(cx))).await;
    let begun = match first {
        Ok(Ok(Some(Ask::Open { open }))) if open.version == proto::VERSION => {
            (shared.prepare)(&open).map(|setup| (open.cwd, setup))
        }
        Ok(Ok(Some(Ask::Open { .. }))) => Err("another version of harness is running".to_owned()),
        Ok(Ok(Some(_))) => Err("the session has to be opened first".to_owned()),
        _ => {
            shared.update(|s| s.greeting -= 1);
            return;
        }
    };
    let (cwd, setup) = match begun {
        Ok(begun) => begun,
        Err(why) => {
            link.send(&Tell::Answer { error: Some(why) });
            let _ = rt::timeout(GREETING, poll_fn(|cx| link.poll_flush(cx))).await;
            shared.update(|s| s.greeting -= 1);
            return;
        }
    };
    let chat = chat::Chat::new(&setup.config, shared.client.clone(), setup.tools);
    let id = shared.update(|s| {
        s.greeting -= 1;
        s.next += 1;
        let entry = Entry {
            id: s.next,
            cwd,
            title: String::new(),
            busy: false,
            viewers: 1,
            mail: Vec::new(),
            waker: None,
        };
        s.sessions.push(entry);
        s.next
    });
    let session = session::Session::new(id, Arc::clone(&shared), chat, link);
    session.run().await;
}
