//! A conversation as it is kept on disk, and how one comes back from there.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::Duration;

use agent::{Agent, Role};
use json::{Decode, Encode, Raw};
use llm::{Block, Message, Part, Reply, Usage as Tokens};
use proto::Event;
use store::{Body, Id, Origin, Session, Store};

use crate::chat::{add, size};

/// Bytes of what came before the last summary that are read again, for
/// people to look at.
const SHOWN: usize = 1 << 20;

/// Where conversations are kept.
#[derive(Clone)]
#[expect(clippy::exhaustive_structs, reason = "made by who has a disk")]
pub struct Keep {
    /// The place.
    pub store: Store,
    /// The file for what users entered.
    pub history: PathBuf,
    /// The time since the Unix epoch.
    pub clock: fn() -> Duration,
}

impl fmt::Debug for Keep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.store.fmt(f)
    }
}

/// What a conversation is had with. Providers' caches and the reasoning of
/// some models hang on every byte of it, so it comes back as it was.
#[derive(Encode, Decode)]
struct Setup<'a> {
    system: Cow<'a, str>,
    tools: Vec<Spec<'a>>,
}

#[derive(Encode, Decode)]
struct Spec<'a> {
    name: Cow<'a, str>,
    description: Cow<'a, str>,
    schema: Cow<'a, str>,
}

impl<'a> Setup<'a> {
    fn new(config: &'a agent::Config) -> Self {
        let spec = |t: &'a llm::Tool| Spec {
            name: Cow::Borrowed(&t.name),
            description: Cow::Borrowed(&t.description),
            schema: Cow::Borrowed(&t.schema),
        };
        Self {
            system: Cow::Borrowed(&config.system),
            tools: config.tools.iter().map(spec).collect(),
        }
    }

    fn config(self) -> agent::Config {
        let tool = |s: Spec<'_>| llm::Tool {
            name: Cow::Owned(s.name.into_owned()),
            description: Cow::Owned(s.description.into_owned()),
            schema: Cow::Owned(s.schema.into_owned()),
        };
        agent::Config {
            system: self.system.into_owned(),
            tools: self.tools.into_iter().map(tool).collect(),
        }
    }
}

/// Writes a conversation down as it goes.
pub(crate) struct Keeper {
    keep: Keep,
    cwd: String,
    /// The file. There is none before there is anything to keep.
    session: Option<Session>,
    /// The entry that has each message of the log.
    entries: Vec<Origin>,
    /// The [`Setup`]'s.
    root: Option<Origin>,
    /// Who answers, as the file has it.
    model: Option<(String, Option<String>)>,
    /// Something was written since the last [`sync`](Self::sync).
    dirty: bool,
}

impl Keeper {
    /// Of a conversation in `cwd` that has not begun.
    pub(crate) fn new(keep: Keep, cwd: &str) -> Self {
        Self {
            keep,
            cwd: cwd.to_owned(),
            session: None,
            entries: Vec::new(),
            root: None,
            model: None,
            dirty: false,
        }
    }

    /// Of one that goes on from where this one is.
    pub(crate) fn fork(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            root: self.root,
            ..Self::new(self.keep.clone(), &self.cwd)
        }
    }

    /// The conversation starts over, as another one.
    pub(crate) fn clear(&mut self) {
        *self = Self::new(self.keep.clone(), &self.cwd);
    }

    /// What it is called on disk, once it is there.
    pub(crate) fn id(&self) -> Option<Id> {
        self.session.as_ref().map(Session::id)
    }

    fn append(&mut self, body: &Body<'_, &dyn Encode>) -> io::Result<Origin> {
        let now = (self.keep.clock)();
        let session = match &mut self.session {
            Some(session) => session,
            none => {
                let from = self.entries.last().copied().or(self.root);
                let random = rt::random_u64() as u32;
                none.insert(self.keep.store.create(now, random, &self.cwd, from)?)
            }
        };
        self.dirty = true;
        Ok(Origin {
            entry: session.append(now, body)?,
            session: session.id(),
        })
    }

    /// The first `count` messages stay; what follows goes on from there.
    fn rewind(&mut self, count: usize) -> io::Result<()> {
        if count >= self.entries.len() {
            return Ok(());
        }
        self.entries.truncate(count);
        self.model = None;
        let now = (self.keep.clock)();
        match (
            self.entries.last().or(self.root.as_ref()),
            &mut self.session,
        ) {
            (Some(to), Some(session)) if to.session == session.id() => {
                session.rewind(now, Some(to.entry))?;
            }
            // It is in the file of the session this one comes from.
            _ => self.session = None,
        }
        Ok(())
    }

    /// Write down what is new in `agent`'s log. `begins`: whether a user
    /// begins a turn with an entry of it.
    pub(crate) fn save(
        &mut self,
        agent: &mut Agent,
        model: (String, Option<String>),
        title: &str,
        begins: impl Fn(usize) -> bool,
    ) -> io::Result<()> {
        let fresh = agent.fresh();
        self.rewind(fresh.start)?;
        if self.root.is_none() {
            self.root = Some(self.append(&Body::Setup(&Setup::new(agent.config())))?);
        }
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.title() != Some(title))
            && !title.is_empty()
        {
            self.append(&Body::Title(title.into()))?;
        }
        if self.model.as_ref() != Some(&model) {
            self.append(&Body::Model {
                model: (&*model.0).into(),
                effort: model.1.as_deref().map(Cow::Borrowed),
            })?;
            self.model = Some(model);
        }
        for at in fresh {
            if begins(at) {
                self.append(&Body::Turn)?;
            }
            let message = &agent.log()[at];
            let entry = match agent.role(at) {
                Role::Said => self.append(&Body::Message(message))?,
                Role::Summary => {
                    // Whoever reads up to here needs no more.
                    let setup = Setup::new(agent.config());
                    self.append(&Body::Setup(&setup))?;
                    self.append(&Body::Summary(message))?
                }
                // It is never seen again. (There is something before it.)
                Role::Aside => match self.entries.last() {
                    Some(&last) => last,
                    None => continue,
                },
            };
            self.entries.push(entry);
        }
        if let Some(session) = &self.session {
            agent.set_history(session.path().to_owned());
        }
        Ok(())
    }

    /// What makes all that survive a power cut, if anything is new.
    pub(crate) fn sync(
        &mut self,
    ) -> Option<impl FnOnce() -> io::Result<()> + Send + 'static + use<>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        self.session.as_ref().map(Session::sync)
    }

    /// Assert that what is on disk is the conversation.
    pub(crate) fn check(&self, agent: &Agent) {
        let Some(session) = &self.session else {
            return;
        };
        if let Ok(found) = read(&self.keep.store, session.id()) {
            let log = found.log.iter().map(|(_, _, m)| m);
            let seen = agent.context();
            // (Nothing is written while a summary is under way.)
            let seen = &seen[..seen.len() - usize::from(agent.is_compacting())];
            assert!(log.eq(seen), "what is kept is what was said");
        }
    }
}

/// What the model does not see any more.
struct Old {
    /// A turn begins with it.
    begins: bool,
    summary: bool,
    message: Message,
}

/// What is found of a session.
#[derive(Default)]
struct Found {
    /// The messages the model gets to see: where they are, whether a turn
    /// begins with each.
    log: Vec<(Origin, bool, Message)>,
    /// Some of those before, for people.
    before: Vec<Old>,
    /// The first of `log` is a summary.
    summed_up: bool,
    model: Option<(String, Option<String>)>,
    root: Option<Origin>,
    config: Option<agent::Config>,
}

fn owned<'a, T: Decode<'a>>(raw: Raw<'a>) -> io::Result<T> {
    json::decode(raw.text()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Read session `id`, from its end.
fn read(store: &Store, id: Id) -> io::Result<Found> {
    let mut found = Found::default();
    let mut size = 0;
    let mut bad = None;
    let mut rooted = false;
    let mut each = |session: Id, entry: store::Entry<'_>| -> io::Result<bool> {
        let origin = Origin {
            session,
            entry: entry.id,
        };
        match entry.body {
            Some(Body::Setup(raw)) => {
                // The one ahead of the first message. (There may be a later
                // one: the disk was full before its summary was written.)
                if !rooted {
                    found.root = Some(origin);
                    rooted = found.summed_up;
                }
                if found.config.is_none() {
                    found.config = Some(owned::<Setup<'_>>(raw)?.config());
                }
            }
            Some(Body::Model { model, effort }) if found.model.is_none() => {
                found.model = Some((model.into_owned(), effort.map(Cow::into_owned)));
            }
            Some(Body::Turn) => {
                if let Some(old) = found.before.last_mut() {
                    old.begins = true;
                } else if let Some((_, begins, _)) =
                    found.log.last_mut().filter(|_| !found.summed_up)
                {
                    *begins = true;
                }
            }
            Some(body @ (Body::Message(raw) | Body::Summary(raw))) => {
                let summary = matches!(body, Body::Summary(_));
                if found.summed_up {
                    size += raw.text().len();
                    // (An old one nobody can read is not worth a word.)
                    if let Ok(message) = owned(raw) {
                        found.before.push(Old {
                            begins: false,
                            summary,
                            message,
                        });
                    }
                } else {
                    found.log.push((origin, false, owned(raw)?));
                    found.summed_up = summary;
                }
            }
            _ => {}
        }
        Ok(size < SHOWN || found.config.is_none() || found.model.is_none())
    };
    let read = store.read(id, None, &mut |session, entry| match each(session, entry) {
        Ok(true) => ControlFlow::Continue(()),
        Ok(false) => ControlFlow::Break(()),
        Err(e) => {
            bad = Some(e);
            ControlFlow::Break(())
        }
    });
    if let Some(bad) = bad {
        return Err(bad);
    }
    // (Without the file of the session it comes from, there may be enough.)
    if !found.summed_up || found.config.is_none() {
        read?;
    }
    found.log.reverse();
    found.before.reverse();
    Ok(found)
}

/// A conversation that comes back.
pub(crate) struct Loaded {
    pub(crate) keeper: Keeper,
    pub(crate) cwd: String,
    pub(crate) title: String,
    pub(crate) model: Option<(String, Option<String>)>,
    pub(crate) config: agent::Config,
    pub(crate) log: Vec<Message>,
    /// Where turns begin in it.
    pub(crate) turns: Vec<usize>,
    /// It begins with a summary.
    summed_up: bool,
    /// Some of what came before, for people.
    before: Vec<Old>,
}

/// Take up session `id`. May take a while.
pub(crate) fn load(keep: &Keep, id: Id) -> io::Result<Loaded> {
    let session = keep.store.open(id)?;
    let found = read(&keep.store, id)?;
    let Some(config) = found.config else {
        let why = "the session has no beginning";
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    };
    let cwd = session.cwd().to_owned();
    let title = session.title().unwrap_or_default().to_owned();
    let mut turns = Vec::new();
    let mut entries = Vec::new();
    let mut log = Vec::new();
    for (at, (entry, begins, message)) in found.log.into_iter().enumerate() {
        if begins {
            turns.push(at);
        }
        entries.push(entry);
        log.push(message);
    }
    Ok(Loaded {
        keeper: Keeper {
            session: Some(session),
            entries,
            root: found.root,
            model: found.model.clone(),
            ..Keeper::new(keep.clone(), &cwd)
        },
        cwd,
        title,
        model: found.model,
        config,
        log,
        turns,
        summed_up: found.summed_up,
        before: found.before,
    })
}

/// What a user began a turn with, or said in one.
pub(crate) fn texts(message: &Message) -> impl Iterator<Item = &str> {
    let parts = match message {
        Message::User(parts) => &parts[..],
        _ => &[],
    };
    let texts = parts.iter().filter_map(text);
    texts.filter(|text| !agent::is_note(text))
}

fn text(part: &Part) -> Option<&str> {
    match part {
        Part::Text(text) => Some(text),
        _ => None,
    }
}

impl Loaded {
    /// What viewers would have seen, about. `title`: what a call is about.
    pub(crate) fn events(&self, title: impl Fn(&str, &str) -> String) -> Vec<Event> {
        let mut replay = Replay {
            events: Vec::new(),
            turn: None,
            input: 0,
            ended: true,
        };
        for old in &self.before {
            replay.entry(old.begins, old.summary, &old.message, &title);
        }
        for (at, message) in self.log.iter().enumerate() {
            let begins = self.turns.binary_search(&at).is_ok();
            replay.entry(begins, at == 0 && self.summed_up, message, &title);
        }
        replay.over();
        replay.events
    }
}

struct Replay {
    events: Vec<Event>,
    /// What the turn under way took.
    turn: Option<proto::Usage>,
    /// How long the conversation was at the last request.
    input: u64,
    /// The model had its say.
    ended: bool,
}

impl Replay {
    fn over(&mut self) {
        if let Some(usage) = self.turn.take() {
            let error = (!self.ended).then(|| "interrupted".to_owned());
            self.events.push(Event::Done { error, usage });
        }
    }

    fn entry(
        &mut self,
        begins: bool,
        summary: bool,
        message: &Message,
        title: &impl Fn(&str, &str) -> String,
    ) {
        match message {
            Message::User(parts) if summary => {
                let (from, to) = (self.input, parts.iter().map(size).sum::<usize>() as u64 / 4);
                if from > 0 {
                    let (within, made) = (self.turn.is_some(), Event::Compacted { from, to });
                    if within {
                        self.events.extend([Event::Shortening, made]);
                    } else {
                        let begun = Event::Compacting { idle: false };
                        let over = Event::Done {
                            error: None,
                            usage: proto::Usage::default(),
                        };
                        self.events.extend([begun, made, over]);
                    }
                }
                self.said(texts(message).skip(1), false);
            }
            Message::User(_) => {
                // (After a note of the loop it goes on.)
                if begins || self.ended && texts(message).next().is_some() {
                    self.over();
                }
                self.said(texts(message), begins);
            }
            // The end of a turn whose beginning is too long ago.
            _ if self.turn.is_none() => {}
            Message::Assistant(reply) => self.reply(reply, title),
            Message::Tools(results) => {
                for (nth, result) in (0..).zip(&results[..]) {
                    let text: String = result.content.iter().filter_map(text).collect();
                    let error = result.is_error;
                    let error = error.then(|| text.lines().next().unwrap_or_default().to_owned());
                    if error.is_none() {
                        self.events.push(Event::Output { nth, text });
                    }
                    self.events.push(Event::Finished { nth, error });
                }
            }
            _ => {}
        }
    }

    fn said<'a>(&mut self, texts: impl Iterator<Item = &'a str>, begins: bool) {
        // (Outside of a turn only a tool speaks without beginning one.)
        let by = if begins || self.turn.is_some() {
            proto::EARLIER
        } else {
            proto::NOBODY
        };
        for text in texts {
            let text = text.to_owned();
            self.events.push(Event::Said { by, text });
            self.turn.get_or_insert_default();
            self.ended = false;
        }
    }

    fn reply(&mut self, reply: &Reply, title: &impl Fn(&str, &str) -> String) {
        for block in &reply.content {
            let event = match block {
                Block::Text { text, .. } => Event::Text { text: text.clone() },
                Block::Thinking { text, .. } => Event::Thinking { text: text.clone() },
                _ => continue,
            };
            self.events.push(event);
        }
        let calls = reply.calls();
        let started = |(nth, call): (u64, llm::Call<'_>)| Event::Started {
            nth,
            title: title(call.name, call.input),
        };
        self.events.extend((0..).zip(calls).map(started));
        self.ended = reply.calls().next().is_none() && reply.stop != llm::Stop::Unfinished;
        let usage: Tokens = reply.usage;
        self.input = usage.input;
        add(self.turn.get_or_insert_default(), usage);
    }
}
