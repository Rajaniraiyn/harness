//! One session: a conversation, its log, and whoever watches it, in a task
//! of its own.

use std::collections::VecDeque;
use std::future::{Future as _, poll_fn};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use proto::{Ask, Change, Event, Link, Open, SessionId, Tell, Usage};

use crate::Shared;
use crate::chat::{Chat, Idle, Kept};
use crate::keep::{self, Loaded};
use crate::log::Log;

/// Requests taken from one viewer, and events from the turn, before the
/// others get their turn.
const BURST: usize = 32;
/// Bytes a viewer may be behind before the turn waits for it, as it would
/// for a terminal of its own.
const BEHIND: usize = 1 << 20;
/// Bytes of the first message that name the session.
const TITLE: usize = 80;

struct Viewer {
    id: u64,
    link: Link,
    /// It waits for the models.
    wants_offers: bool,
}

/// What a session begins with.
pub(crate) struct Past {
    pub(crate) chat: Chat,
    pub(crate) log: Log,
    /// Whoever comes first has the log from this one.
    pub(crate) from: Option<SessionId>,
}

pub(crate) struct Session {
    id: SessionId,
    /// Where it runs, for those that begin from it.
    open: Arc<Open>,
    shared: Arc<Shared>,
    chat: Chat,
    /// Who said what that the model did not hear yet. The turn under way, if
    /// any, has all of it to take along; the next begins with what is left.
    queue: VecDeque<(u64, String)>,
    log: Log,
    viewers: Vec<Viewer>,
    next_viewer: u64,
    /// Until something is to be done about [being idle](Chat::idle).
    nap: Option<rt::Sleep>,
    /// The last viewer wants no more of it.
    quit: Option<Link>,
    /// Somebody went on elsewhere, and may come back.
    forked: bool,
    /// Which viewers go on with a saved session, once it is here.
    leaving: Vec<(u64, rt::JoinHandle<io::Result<Loaded>>)>,
}

impl Session {
    pub(crate) fn new(
        id: SessionId,
        open: Arc<Open>,
        shared: Arc<Shared>,
        past: Past,
        link: Link,
    ) -> Self {
        let Past { chat, log, from } = past;
        let mut session = Self {
            id,
            open,
            shared,
            chat,
            queue: VecDeque::new(),
            log,
            viewers: Vec::new(),
            next_viewer: 1,
            nap: None,
            quit: None,
            forked: false,
            leaving: Vec::new(),
        };
        session.join(link, from);
        session
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await;
        // The turn, if any, ends here; only then do the links close.
        drop(self.chat);
    }

    /// Whoever comes is told the model and the log so far.
    fn join(&mut self, mut link: Link, from: Option<SessionId>) {
        let viewer = self.next_viewer;
        self.next_viewer += 1;
        self.quit = None;
        link.send(&Tell::Opened {
            session: self.id,
            viewer,
            background: self.shared.background,
            left: self.shared.left(self.id),
            from,
        });
        link.send(&Tell::Model {
            model: self.chat.model(),
        });
        for event in self.log.iter().filter(|_| from.is_none()) {
            link.send_line(&proto::event_line(event));
        }
        self.viewers.push(Viewer {
            id: viewer,
            link,
            wants_offers: false,
        });
    }

    fn is_busy(&self) -> bool {
        self.chat.is_busy() || !self.queue.is_empty()
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut again = false;
        for link in self.shared.mail(self.id, cx.waker()) {
            self.join(link, None);
        }
        for i in (0..self.viewers.len()).rev() {
            again |= self.hear(i, cx);
        }
        if let Poll::Ready(errors) = self.chat.models.poll(cx) {
            self.offer(errors);
        }
        while let Poll::Ready(news) = self.chat.poll_news(cx) {
            self.say(proto::NOBODY, news);
        }
        again |= self.advance(cx);
        self.save();
        self.leave(cx);
        for i in (0..self.viewers.len()).rev() {
            if let Poll::Ready(Err(_)) = self.viewers[i].link.poll_flush(cx) {
                self.viewers.swap_remove(i);
            }
        }
        if cfg!(debug_assertions) {
            self.chat.check();
            assert!(self.chat.waiting() <= self.queue.len(), "it is on record");
            self.log.check();
        }
        let watched = !self.viewers.is_empty();
        let keep =
            (self.shared.background || self.forked) && (self.is_busy() || !self.log.is_empty());
        // Whoever just came (it would have woken us) is not left standing.
        let done = !watched && (self.quit.is_some() || !keep);
        if self.shared.publish(self.id, |entry| {
            entry.busy = self.is_busy();
            entry.viewers = self.viewers.len() as u64;
            entry.saved = self.chat.saved();
            done && entry.mail.is_empty()
        }) {
            return Poll::Ready(());
        }
        if again || done {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    /// Hear viewer `i` out. Whether there may be more.
    fn hear(&mut self, i: usize, cx: &mut Context<'_>) -> bool {
        for _ in 0..BURST {
            let stays = match self.viewers[i].link.poll_next::<Ask>(cx) {
                Poll::Pending => return false,
                Poll::Ready(Ok(Some(ask))) => self.ask(i, ask),
                // It left, or does not make sense.
                Poll::Ready(Ok(None) | Err(_)) => {
                    self.viewers.swap_remove(i);
                    false
                }
            };
            if !stays {
                return false;
            }
        }
        true
    }

    /// Do what viewer `i` asks. Whether it is still here.
    fn ask(&mut self, i: usize, ask: Ask) -> bool {
        match ask {
            Ask::Open { .. } => self.answer(i, Some("already open".to_owned())),
            Ask::Say { text } => self.say(self.viewers[i].id, text),
            Ask::Unsay => self.unsay(i),
            Ask::Usage => {
                let (context, usage) = (self.chat.context(), self.chat.usage());
                self.viewers[i].link.send(&Tell::Usage { context, usage });
            }
            Ask::Cancel => {
                // What was said just now is what is to be stopped.
                if !self.chat.is_busy() {
                    self.begin();
                }
                if self.chat.is_busy() {
                    self.heard(self.chat.waiting());
                    self.chat.cancel();
                    let usage = self.chat.turn_usage();
                    self.tell(Event::Cancelled { usage });
                }
            }
            Ask::Clear => {
                self.queue.clear();
                self.chat.clear();
                self.log.clear();
                self.name("");
                self.send(&Tell::Event {
                    event: Event::Cleared,
                });
            }
            Ask::Compact { focus } => {
                let error = if self.is_busy() {
                    Some("a reply is under way".to_owned())
                } else {
                    self.compact(focus.as_deref(), false).err()
                };
                if error.is_some() {
                    self.answer(i, error);
                }
            }
            Ask::Turns => {
                let turns = self.chat.turns().map(|t| title(t).to_owned()).collect();
                self.viewers[i].link.send(&Tell::Turns { turns });
            }
            Ask::Rewind { .. } | Ask::Fork if self.is_busy() => {
                self.answer(i, Some("a reply is under way".to_owned()));
            }
            Ask::Rewind { to } => {
                let by = self.viewers[i].id;
                let nth = usize::try_from(to).ok();
                match nth.and_then(|nth| self.chat.rewind(nth)) {
                    Some(text) => self.tell(Event::Rewound { by, text }),
                    None => self.answer(i, Some(format!("no message {}", to.saturating_add(1)))),
                }
            }
            Ask::Fork => return self.fork(i),
            Ask::Change { to, sure } => {
                let kept = self.chat.change(&to, sure).err();
                self.changed(i, to, kept);
            }
            Ask::Discover => {
                self.viewers[i].wants_offers = true;
                if !self.chat.discover() {
                    self.offer(Vec::new());
                }
            }
            Ask::Sessions => {
                let sessions = self.shared.sessions(self.id);
                self.viewers[i].link.send(&Tell::Sessions { sessions });
            }
            Ask::Warm => self.chat.warm_up(),
            Ask::Attach { session: name } => {
                match (self.shared.running(&name), &self.shared.keep) {
                    (Some(session), _) if session != self.id => {
                        let viewer = self.viewers.swap_remove(i);
                        self.shared.hand(session, viewer.link);
                        return false;
                    }
                    (None, Some(keep)) => {
                        let keep = keep.clone();
                        let load = move || keep::load(&keep, keep.store.named(&name)?);
                        let loading = rt::spawn_blocking(load);
                        self.leaving.push((self.viewers[i].id, loading));
                    }
                    _ => self.answer(i, Some(format!("no other session {name}"))),
                }
            }
            Ask::Quit => {
                let viewer = self.viewers.swap_remove(i);
                if self.viewers.is_empty() {
                    self.queue.clear();
                    self.chat.cancel();
                    self.quit = Some(viewer.link);
                }
                return false;
            }
        }
        true
    }

    /// What viewer `i` asked for is done, or what went wrong.
    fn answer(&mut self, i: usize, error: Option<String>) {
        self.viewers[i].link.send(&Tell::Answer { error });
    }

    /// Viewer `i` goes on in a session of its own that begins like this one.
    /// Whether it is still here.
    fn fork(&mut self, i: usize) -> bool {
        match (self.shared.prepare)((*self.open).clone()) {
            Ok(setup) => {
                let past = Past {
                    chat: self.chat.fork(setup.tools),
                    log: self.log.clone(),
                    from: Some(self.id),
                };
                let link = self.viewers.swap_remove(i).link;
                let title = self.shared.title(self.id);
                let (open, shared) = (Arc::clone(&self.open), Arc::clone(&self.shared));
                self.forked = true;
                drop(rt::spawn(crate::begin(shared, open, title, past, link)));
                false
            }
            Err(why) => {
                self.viewers[i]
                    .link
                    .send(&Tell::Answer { error: Some(why) });
                true
            }
        }
    }

    /// Whoever wants to go on with a saved session does, once it is read.
    fn leave(&mut self, cx: &mut Context<'_>) {
        for at in (0..self.leaving.len()).rev() {
            let (viewer, loading) = &mut self.leaving[at];
            let Poll::Ready(loaded) = Pin::new(loading).poll(cx) else {
                continue;
            };
            let id = *viewer;
            drop(self.leaving.swap_remove(at));
            // (It may have left altogether.)
            let Some(i) = self.viewers.iter().position(|v| v.id == id) else {
                continue;
            };
            let loaded = loaded.map_err(|e| e.to_string());
            match loaded.and_then(|l| crate::resume(&self.shared, &self.open, l)) {
                Ok((open, title, past)) => {
                    let link = self.viewers.swap_remove(i).link;
                    let shared = Arc::clone(&self.shared);
                    drop(rt::spawn(crate::begin(shared, open, title, past, link)));
                }
                Err(why) => self.answer(i, Some(why)),
            }
        }
    }

    /// Write down what is new, and make sure of it when a turn ends.
    fn save(&mut self) {
        if self.chat.is_unsaved() {
            let title = self.shared.title(self.id);
            if let Err(error) = self.chat.save(&title) {
                self.tell(Event::Unsaved { error });
            }
        }
        // (A hub of one front end ends with it, and that should not wait.)
        if !self.chat.is_busy()
            && self.shared.background
            && let Some(keeper) = &mut self.chat.keeper
            && let Some(sync) = keeper.sync()
        {
            // (It is written; only a power cut now would take it.)
            drop(rt::spawn_blocking(sync));
        }
    }

    /// The model hears `text` as soon as it can.
    fn say(&mut self, by: u64, text: String) {
        if self.chat.is_busy() {
            self.chat.steer(&text);
        }
        self.queue.push_back((by, text));
    }

    /// Take back what viewer `i` said and no request has yet.
    fn unsay(&mut self, i: usize) {
        // What waits without a turn is about to begin one.
        if !self.chat.is_busy() {
            self.begin();
        }
        let viewer = &mut self.viewers[i];
        // Those before are taken, if not told yet.
        let taken = self.queue.len() - self.chat.waiting();
        let (mut at, mut kept, mut texts) = (0, 0, Vec::new());
        self.queue.retain_mut(|(by, text)| {
            at += 1;
            let ours = *by == viewer.id;
            if ours && at > taken {
                texts.push(std::mem::take(text));
                return false;
            }
            kept += u64::from(ours);
            true
        });
        viewer.link.send(&Tell::Unsaid { kept, texts });
        self.chat.unsteer();
        for (_, text) in self.queue.iter().skip(taken) {
            self.chat.steer(text);
        }
    }

    /// Call the session so, in lists of them.
    fn name(&self, title: &str) {
        if let Some(entry) = self.shared.lock().session(self.id) {
            title.clone_into(&mut entry.title);
        }
    }

    /// Everybody hears of the model, then viewer `i` that this was its doing;
    /// or it alone hears why not.
    fn changed(&mut self, i: usize, to: Change, kept: Option<Kept>) {
        let tell = match kept {
            None => {
                let model = self.chat.model();
                self.send(&Tell::Model { model });
                Tell::Answer { error: None }
            }
            Some(Kept::None) => Tell::Answer {
                error: Some(self.chat.no_model()),
            },
            Some(Kept::Cached(cached, cost)) => Tell::Sure { to, cached, cost },
        };
        self.viewers[i].link.send(&tell);
    }

    /// Sum the conversation up; or why not.
    fn compact(&mut self, focus: Option<&str>, idle: bool) -> Result<(), String> {
        self.chat.compact(focus)?;
        self.tell(Event::Compacting { idle });
        Ok(())
    }

    /// Nothing is under way. Whether that is to change.
    fn doze(&mut self, cx: &mut Context<'_>) -> bool {
        // (A turn goes on without anybody.)
        let watched = !self.viewers.is_empty() || self.chat.is_busy();
        self.chat.poll_warm(cx);
        let Some((at, what)) = self.chat.idle().filter(|_| watched) else {
            self.nap = None;
            return false;
        };
        let nap = self.nap.get_or_insert_with(|| rt::sleep_until(at));
        if nap.deadline() != at {
            nap.reset(at);
        }
        if Pin::new(nap).poll(cx).is_pending() {
            return false;
        }
        match what {
            // (To be polled at once.)
            Idle::Warm => self.chat.warm(),
            Idle::Compact => {
                let _ = self.compact(None, true);
            }
        }
        true
    }

    /// The models are known: tell who asked.
    fn offer(&mut self, errors: Vec<String>) {
        let tell = Tell::Offers {
            models: self.chat.models.offers(),
            errors,
        };
        for v in &mut self.viewers {
            if std::mem::take(&mut v.wants_offers) {
                v.link.send(&tell);
            }
        }
    }

    /// Carry on with the turn, or begin the next. Whether there may be more.
    fn advance(&mut self, cx: &mut Context<'_>) -> bool {
        for _ in 0..BURST {
            if self.viewers.iter().any(|v| v.link.backlog() > BEHIND) {
                // Writing to it goes on, which wakes us.
                return false;
            }
            if !self.chat.is_busy() {
                if !self.begin() && !self.doze(cx) {
                    return false;
                }
                continue;
            }
            match self.chat.poll_event(cx) {
                Poll::Ready(Some(event)) => self.tell(event),
                Poll::Ready(None) => self.heard(self.chat.waiting()),
                Poll::Pending if self.doze(cx) => {}
                Poll::Pending => return false,
            }
        }
        true
    }

    /// Begin a turn with all that was said, if anything was.
    fn begin(&mut self) -> bool {
        let Some((_, text)) = self.queue.front() else {
            return false;
        };
        if self.log.is_empty() {
            self.name(title(text));
        }
        let started = {
            let news = self.queue.iter().all(|(by, _)| *by == proto::NOBODY);
            let texts = self.queue.iter().map(|(_, text)| &**text);
            self.chat.start(texts, news)
        };
        self.heard(0);
        if !started {
            self.tell(Event::Done {
                error: Some(format!("error: {}", self.chat.no_model())),
                usage: Usage::default(),
            });
        }
        true
    }

    /// The model has heard all that was said but the last `waiting`.
    fn heard(&mut self, waiting: usize) {
        while self.queue.len() > waiting
            && let Some((by, text)) = self.queue.pop_front()
        {
            self.tell(Event::Said { by, text });
        }
    }

    /// The log goes on.
    fn tell(&mut self, event: Event) {
        if !self.viewers.is_empty() {
            self.send_line(&proto::event_line(&event));
        }
        self.log.push(event);
    }

    fn send(&mut self, tell: &Tell) {
        self.send_line(&json::encode(tell));
    }

    fn send_line(&mut self, line: &str) {
        for v in &mut self.viewers {
            v.link.send_line(line);
        }
    }
}

/// What a message is called in a list.
fn title(text: &str) -> &str {
    let line = text.trim().lines().next().unwrap_or_default();
    &line[..line.floor_char_boundary(TITLE)]
}
