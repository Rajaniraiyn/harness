//! One session: a conversation, its log, and whoever watches it, in a task
//! of its own.

use std::collections::VecDeque;
use std::future::{Future as _, poll_fn};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use proto::{Ask, Choice, Event, Link, Open, SessionId, Tell, Usage, words};

use crate::Shared;
use crate::chat::{Change, Chat, Idle, Kept, News};
use crate::command::{self, About, Command, Id};
use crate::keep::{self, Loaded};
use crate::log::Log;
use crate::mention::{Place, Stamp, mention};

/// Requests taken from one viewer, and events from the turn, before the
/// others get their turn.
const BURST: usize = 32;
/// Bytes a viewer may be behind before the turn waits for it, as it would
/// for a terminal of its own.
const BEHIND: usize = 1 << 20;
/// Bytes of the first message that name the session.
const TITLE: usize = 80;

/// What somebody is typing.
struct Typing {
    nth: u64,
    /// The end of what is before the cursor,
    text: String,
    /// which is so far into the input.
    at: u64,
}

/// A front end. It may move from one session to another.
pub(crate) struct Viewer {
    id: u64,
    pub(crate) link: Link,
    /// Lines that wait for the turn to end: commands, and what comes after
    /// them.
    queue: VecDeque<String>,
    /// How much of what it asked the next [`Tell::State`] is about,
    seen: u64,
    /// and what the last one said: that, whether the session works, and how
    /// many lines wait. (Others cannot, without its asking for something.)
    told: Option<(u64, bool, usize, u64, u64)>,
    /// How many questions it was asked, and what the last one is about while
    /// it is open.
    asked: u64,
    question: Option<About>,
    /// It waits for the models.
    wants_offers: bool,
    typing: Option<Typing>,
    /// It did not hear yet what fits there. (Keys may come faster than
    /// answers are found: only the last counts.)
    wondering: bool,
    /// Where the mention begins for which git's index was looked at.
    mention: Option<u64>,
    recalling: Option<rt::JoinHandle<Vec<String>>>,
    /// It goes on with a saved session, once that is here.
    leaving: Option<rt::JoinHandle<io::Result<Loaded>>>,
}

impl Viewer {
    pub(crate) fn new(link: Link) -> Self {
        Self {
            id: 0,
            link,
            queue: VecDeque::new(),
            seen: 0,
            told: None,
            asked: 0,
            question: None,
            wants_offers: false,
            typing: None,
            wondering: false,
            mention: None,
            recalling: None,
            leaving: None,
        }
    }

    /// It is somewhere else now: what it typed is of no more interest, once
    /// that is answered.
    fn typed(&mut self) {
        self.mention = None;
        if !self.wondering {
            self.typing = None;
        }
    }

    /// What came of its command.
    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.link.send(&Tell::Note {
            text,
            failed: false,
        });
    }

    /// Its command did not work.
    pub(crate) fn failed(&mut self, why: impl Into<String>) {
        let text = why.into();
        self.link.send(&Tell::Note { text, failed: true });
    }

    /// Ask it that; or, if it was already, tell it what there is by now.
    fn ask(&mut self, about: About, question: proto::Question) {
        if self.question.as_ref() != Some(&about) {
            self.asked += 1;
            self.question = Some(about);
        }
        self.link.send(&Tell::Question {
            nth: self.asked,
            question,
        });
    }
}

/// What a session begins with.
pub(crate) struct Past {
    /// Where it runs, and what it is called.
    pub(crate) open: Arc<Open>,
    pub(crate) title: String,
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
    /// The files here, once somebody typed a mention, and which listing
    /// of them was looked at.
    place: Option<Arc<Place>>,
    listing: Option<Stamp>,
}

impl Session {
    pub(crate) fn new(id: SessionId, shared: Arc<Shared>, past: Past, viewer: Viewer) -> Self {
        let Past {
            open,
            chat,
            log,
            from,
            ..
        } = past;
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
            place: None,
            listing: None,
        };
        session.join(viewer, from);
        session
    }

    pub(crate) async fn run(mut self) {
        poll_fn(|cx| self.poll(cx)).await;
        // The turn, if any, ends here; only then do the links close.
        drop(self.chat);
        if let Some(recall) = &self.shared.recall {
            recall.written().await;
        }
        if let Some(link) = self.quit {
            crate::part(link).await;
        }
    }

    /// Whoever comes is told the model and the log so far.
    fn join(&mut self, mut viewer: Viewer, from: Option<SessionId>) {
        self.quit = None;
        viewer.id = self.next_viewer;
        self.next_viewer += 1;
        viewer.told = None;
        viewer.typed();
        let note = match from {
            Some(from) => format!("forked; /resume {from} gets back"),
            // (Whoever begins may have meant to go on.)
            None if self.log.is_empty() => self.shared.left(&self.open.cwd),
            None => String::new(),
        };
        let link = &mut viewer.link;
        link.send(&Tell::Opened {
            session: self.id,
            viewer: viewer.id,
            note,
            from,
        });
        link.send(&Tell::Model {
            model: self.chat.model(),
        });
        if from.is_none() {
            self.log
                .each(|event| link.send_written(&proto::event_message(event)));
        }
        self.viewers.push(viewer);
    }

    fn is_busy(&self) -> bool {
        self.chat.is_busy() || !self.queue.is_empty()
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut again = false;
        for viewer in self.shared.mail(self.id, cx.waker()) {
            self.join(viewer, None);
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
        // (In this order: a listing asked for wakes us when it is there.)
        for i in 0..self.viewers.len() {
            if std::mem::take(&mut self.viewers[i].wondering) {
                self.suggest(i);
            }
        }
        self.look(cx);
        for i in (0..self.viewers.len()).rev() {
            again |= self.go_on(i, cx);
        }
        self.state();
        if let Some(link) = &mut self.quit {
            let _ = link.poll_flush(cx);
        }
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
        let viewer = &mut self.viewers[i];
        match ask {
            Ask::Open { .. } => viewer.failed("already open"),
            Ask::Enter { text } => {
                viewer.seen += 1;
                viewer.typed();
                if let Some(recall) = &self.shared.recall
                    && !text.trim().is_empty()
                {
                    recall.add(text.clone());
                }
                let line = text.trim();
                // (That does not wait.)
                if let Some(Command::Known(Id::Exit, how)) = command::parse(line) {
                    return self.exit(i, how);
                }
                if !line.is_empty() {
                    viewer.queue.push_back(line.to_owned());
                }
                return self.next_lines(i);
            }
            Ask::Unsay => self.unsay(i),
            Ask::Cancel => {
                viewer.seen += 1;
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
            Ask::Answer { nth, value } => {
                viewer.seen += 1;
                if nth == viewer.asked
                    && let Some(about) = viewer.question.take()
                    && let Some(value) = value
                    && !self.answered(i, about, &value)
                {
                    return false;
                }
                return self.next_lines(i);
            }
            Ask::Suggest { nth, text, at } => {
                viewer.typing = Some(Typing { nth, text, at });
                viewer.wondering = true;
            }
            Ask::Took { value } => {
                if let Some(place) = &self.place {
                    place.took(&value);
                }
            }
            Ask::History => match &self.shared.recall {
                Some(recall) => {
                    viewer.recalling = Some(rt::spawn(Arc::clone(recall).lines()));
                }
                None => viewer.link.send(&Tell::History { lines: Vec::new() }),
            },
            Ask::Warm => self.chat.warm_up(),
            Ask::Leave { ask } => {
                viewer.seen += 1;
                let how = match ask {
                    true => None,
                    false if self.is_busy() => Some(command::BACKGROUND),
                    false => Some(command::STOP),
                };
                return self.exit(i, how);
            }
        }
        true
    }

    /// Viewer `i` decided. Whether it is still here.
    fn answered(&mut self, i: usize, about: About, value: &str) -> bool {
        match about {
            About::Command(id) => self.command(i, id, Some(value.trim())),
            About::Sure(to) => match value {
                command::YES => {
                    self.change(i, to, true);
                    true
                }
                command::COMPACT => {
                    let change = command::change_line(&to);
                    self.viewers[i].queue.push_front(change);
                    self.command(i, Id::Compact, None)
                }
                _ => true,
            },
        }
    }

    /// Do what viewer `i` entered, in order, until something has to wait.
    /// Messages do not wait for the turn to end: the model hears them in the
    /// middle. Whether it is still here.
    fn next_lines(&mut self, i: usize) -> bool {
        loop {
            let busy = self.is_busy();
            let viewer = &mut self.viewers[i];
            if viewer.question.is_some() || viewer.leaving.is_some() {
                return true;
            }
            let Some(line) = viewer.queue.pop_front() else {
                return true;
            };
            let Some(command) = command::parse(&line) else {
                let id = viewer.id;
                self.say(id, line);
                continue;
            };
            if busy {
                viewer.queue.push_front(line);
                return true;
            }
            viewer.link.send(&Tell::Ran { text: line.clone() });
            let stays = match command {
                Command::Known(id, arg) => self.command(i, id, arg),
                Command::Unknown(word) => {
                    viewer.failed(format!("unknown command /{word} (try /help)"));
                    true
                }
            };
            if !stays {
                return false;
            }
        }
    }

    /// Do this for viewer `i`. Whether it is still here.
    fn command(&mut self, i: usize, id: Id, arg: Option<&str>) -> bool {
        let busy = self.is_busy();
        let viewer = &mut self.viewers[i];
        match (id, arg) {
            (Id::Help, _) => viewer.link.send(&Tell::Help {
                commands: command::help(),
            }),
            (Id::Exit, how) => return self.exit(i, how),
            (Id::Usage, _) => {
                viewer.note(words::usage(self.chat.context(), self.chat.usage()));
            }
            (Id::Model | Id::Effort | Id::Resume | Id::Rewind, None) => {
                if id == Id::Model {
                    viewer.wants_offers = self.chat.discover();
                }
                self.complete(i, id);
            }
            (Id::Model, Some(name)) => self.change(i, Change::Model(name.to_owned()), false),
            // What a model takes is for its server to say: names tell only so
            // much.
            (Id::Effort, Some(level)) => {
                let level = Some(level).filter(|&l| l != command::DEFAULT);
                self.change(i, Change::Effort(level.map(str::to_owned)), false);
            }
            (Id::Resume, Some(name)) => return self.attach(i, name),
            // (It was not when that was asked, or another viewer is faster.)
            (Id::Clear | Id::Compact | Id::Rewind | Id::Fork, _) if busy => {
                viewer.failed("a reply is under way");
            }
            (Id::Clear, _) => {
                self.chat.clear();
                self.log.clear();
                self.name("");
                self.send(&Tell::Event {
                    event: Event::Cleared,
                });
            }
            (Id::Compact, focus) => {
                if let Err(why) = self.compact(focus, false) {
                    self.viewers[i].failed(why);
                }
            }
            (Id::Rewind, Some(number)) => {
                let by = viewer.id;
                let nth = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                match nth.and_then(|nth| self.chat.rewind(nth)) {
                    Some(text) => self.tell(Event::Rewound { by, text }),
                    None => viewer.failed(format!("no message {number}")),
                }
            }
            (Id::Fork, _) => return self.fork(i),
        }
        true
    }

    /// Viewer `i` leaves, or is asked how. Whether it is still here.
    fn exit(&mut self, i: usize, how: Option<&str>) -> bool {
        let goes_on = self.shared.background && self.is_busy();
        let background = match how {
            Some(command::STOP) => false,
            Some(command::BACKGROUND) if self.shared.background => true,
            _ if goes_on => {
                self.complete(i, Id::Exit);
                return true;
            }
            _ => false,
        };
        let mut link = self.viewers.swap_remove(i).link;
        link.send(&Tell::Bye { background });
        if background || !self.viewers.is_empty() {
            drop(rt::spawn(crate::part(link)));
        } else {
            self.queue.clear();
            self.chat.cancel();
            self.quit = Some(link);
        }
        false
    }

    /// Viewer `i` goes on with the session of that name. Whether it is still
    /// here.
    fn attach(&mut self, i: usize, name: &str) -> bool {
        match (self.shared.running(name), &self.shared.keep) {
            (Some(session), _) if session != self.id => {
                let viewer = self.viewers.swap_remove(i);
                self.shared.hand(session, viewer);
                return false;
            }
            (None, Some(keep)) => {
                let (keep, name) = (keep.clone(), name.to_owned());
                let load = move || keep::load(&keep, keep.store.named(&name)?);
                self.viewers[i].leaving = Some(rt::spawn_blocking(load));
            }
            _ => self.viewers[i].failed(format!("no other session {name}")),
        }
        true
    }

    /// What there is to complete command `id` with, and what is set.
    fn choices(&self, id: Id) -> (Vec<Choice>, String) {
        let model = || self.chat.model();
        match id {
            Id::Model => (self.chat.models.offers(), model().name.unwrap_or_default()),
            Id::Effort => {
                let now = model().effort;
                let levels = command::levels(self.chat.efforts(), now.as_deref());
                (levels, command::level(now.as_deref()).to_owned())
            }
            Id::Resume => (self.shared.sessions(self.id, &self.open.cwd), String::new()),
            Id::Rewind => (command::turns(self.chat.turns().map(title)), String::new()),
            _ => (command::exits(), String::new()),
        }
    }

    /// Let viewer `i` choose the rest of command `id`.
    fn complete(&mut self, i: usize, id: Id) {
        let (choices, now) = self.choices(id);
        let viewer = &mut self.viewers[i];
        let more = id == Id::Model && viewer.wants_offers;
        let question = command::question(id, choices, &now, more);
        viewer.ask(About::Command(id), question);
    }

    /// Tell viewer `i` what fits where it types.
    fn suggest(&mut self, i: usize) {
        let Some(typing) = self.viewers[i].typing.take() else {
            return;
        };
        let Typing { nth, ref text, at } = typing;
        let mut found = None;
        if at == 0 {
            found = command::suggest(text, |id| {
                // (With none, it would only be asked again.)
                if id == Id::Model && !self.chat.models.asked {
                    self.viewers[i].wants_offers = self.chat.discover();
                }
                match id {
                    Id::Model | Id::Effort => self.choices(id).0,
                    _ => Vec::new(),
                }
            });
        }
        let viewer = &mut self.viewers[i];
        if found.is_none() {
            let typed = mention(text);
            let start = typed.map(|(start, ..)| at + start as u64);
            let known = std::mem::replace(&mut viewer.mention, start);
            if let Some((start, query, quoted)) = typed {
                let place = || self.shared.place(&self.open.cwd);
                let place = self.place.get_or_insert_with(place);
                // Once for each: git may have added files since.
                if known != viewer.mention || query.is_empty() {
                    place.look();
                }
                found = Some((start, place.suggest(query, quoted)));
            }
        }
        let (start, choices) = found.unwrap_or_default();
        viewer.link.send(&Tell::Suggestions {
            nth,
            start: at + start as u64,
            choices,
        });
        viewer.typing = Some(typing);
    }

    /// There may be other files than before.
    fn look(&mut self, cx: &mut Context<'_>) {
        if let Some(place) = &self.place
            && place.changed(&mut self.listing, cx.waker())
        {
            for i in 0..self.viewers.len() {
                if self.viewers[i].mention.is_some() {
                    self.suggest(i);
                }
            }
        }
    }

    /// What viewer `i` waits for may be here. Whether there may be more.
    fn go_on(&mut self, i: usize, cx: &mut Context<'_>) -> bool {
        let viewer = &mut self.viewers[i];
        if let Some(job) = &mut viewer.recalling
            && let Poll::Ready(lines) = Pin::new(job).poll(cx)
        {
            viewer.recalling = None;
            viewer.link.send(&Tell::History { lines });
        }
        if let Some(job) = &mut viewer.leaving
            && let Poll::Ready(loaded) = Pin::new(job).poll(cx)
        {
            viewer.leaving = None;
            let loaded = loaded.map_err(|e| e.to_string());
            match loaded.and_then(|l| crate::resume(&self.shared, &self.open, l)) {
                Ok(past) => return self.move_on(i, past),
                Err(why) => viewer.failed(why),
            }
        }
        // The turn may be over, for which its commands wait.
        let waited = self.viewers[i].queue.len();
        waited > 0 && (!self.next_lines(i) || self.viewers[i].queue.len() < waited)
    }

    /// Viewer `i` leaves for a session that begins like this. (It is not
    /// here any more.)
    fn move_on(&mut self, i: usize, past: Past) -> bool {
        let viewer = self.viewers.swap_remove(i);
        let shared = Arc::clone(&self.shared);
        drop(rt::spawn(crate::begin(shared, past, viewer)));
        false
    }

    /// Tell everybody where things are, if that is news.
    fn state(&mut self) {
        let busy = self.is_busy();
        let (context, window) = (self.chat.context(), self.chat.window());
        for v in &mut self.viewers {
            // (That is not taken care of yet.)
            if v.leaving.is_some() {
                continue;
            }
            let said = self.queue.iter().filter(|(by, _)| *by == v.id);
            let waits = said.map(|(_, text)| text).chain(&v.queue);
            let now = Some((v.seen, busy, waits.clone().count(), context, window));
            if v.told != now {
                let waits = waits.cloned().collect();
                v.told = now;
                v.link.send(&Tell::State {
                    seen: v.seen,
                    busy,
                    waits,
                    context,
                    window,
                });
            }
        }
    }

    /// Viewer `i` goes on in a session of its own that begins like this one.
    /// Whether it is still here.
    fn fork(&mut self, i: usize) -> bool {
        match (self.shared.prepare)(Arc::clone(&self.open)) {
            Ok(setup) => {
                let past = Past {
                    open: Arc::clone(&self.open),
                    title: self.shared.title(self.id),
                    chat: self
                        .chat
                        .fork(crate::converse(&self.shared, &self.open, setup)),
                    log: self.log.clone(),
                    from: Some(self.id),
                };
                self.forked = true;
                self.move_on(i, past)
            }
            Err(why) => {
                self.viewers[i].failed(why);
                true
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

    /// Take back what viewer `i` entered and nobody did anything about yet.
    fn unsay(&mut self, i: usize) {
        // What waits without a turn is about to begin one.
        if !self.chat.is_busy() {
            self.begin();
        }
        let viewer = &mut self.viewers[i];
        viewer.seen += 1;
        // Those before are taken, if not told yet.
        let taken = self.queue.len() - self.chat.waiting();
        let (mut at, mut texts) = (0, Vec::new());
        self.queue.retain_mut(|(by, text)| {
            at += 1;
            let ours = *by == viewer.id;
            if ours && at > taken {
                texts.push(std::mem::take(text));
                return false;
            }
            true
        });
        texts.extend(viewer.queue.drain(..));
        viewer.link.send(&Tell::Unsaid { texts });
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

    /// Do that if viewer `i` is `sure`, or it breaks no cache. Then everybody
    /// hears of the model.
    fn change(&mut self, i: usize, to: Change, sure: bool) {
        match self.chat.change(&to, sure) {
            Ok(()) => {
                let model = self.chat.model();
                let note = format!("model: {model}");
                self.send(&Tell::Model { model });
                self.viewers[i].note(note);
            }
            Err(Kept::None) => {
                let why = self.chat.no_model();
                self.viewers[i].failed(why);
            }
            Err(Kept::Cached(cached, cost)) => {
                let question = command::sure(&to, cached, cost, &self.chat.model());
                self.viewers[i].ask(About::Sure(to), question);
            }
        }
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
        self.chat.poll_linger(cx);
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
    #[expect(clippy::needless_pass_by_value, reason = "they are done with")]
    fn offer(&mut self, errors: Vec<String>) {
        for i in 0..self.viewers.len() {
            let viewer = &mut self.viewers[i];
            if !std::mem::take(&mut viewer.wants_offers) {
                continue;
            }
            for error in &errors {
                viewer.failed(&**error);
            }
            if viewer.question == Some(About::Command(Id::Model)) {
                self.complete(i, Id::Model);
            } else {
                viewer.wondering = true;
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
                Poll::Ready(News::Event(event)) => {
                    let summed_up = matches!(event, Event::Compacted { .. });
                    self.tell(event);
                    if summed_up && !self.chat.is_busy() {
                        let usage = self.chat.turn_usage();
                        self.tell(Event::Done { error: None, usage });
                    }
                }
                Poll::Ready(News::Heard) => self.heard(self.chat.waiting()),
                Poll::Ready(News::Added(message)) => self.log.share(&message),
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
            self.send_written(&proto::event_message(&event));
        }
        self.log.push(event);
    }

    fn send(&mut self, tell: &Tell) {
        self.send_written(&proto::written(tell));
    }

    fn send_written(&mut self, message: &[u8]) {
        for v in &mut self.viewers {
            v.link.send_written(message);
        }
    }
}

/// What a message is called in a list.
fn title(text: &str) -> &str {
    let line = text.trim().lines().next().unwrap_or_default();
    &line[..line.floor_char_boundary(TITLE)]
}
