//! A conversation: an [`agent::Agent`] on the real network, and the choice
//! of model and effort.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Agent, Outcome, Tool, Turn};
use llm::{Message, Part, Provider, Reply, Stop};
use proto::{Event, Usage};

use crate::host::{World, fetch};
use crate::keep::{Keeper, Loaded, texts};
use crate::line;
use crate::models::Models;
use crate::sub;

/// Who answers, and how.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// The servers to choose from; the first is preferred.
    pub providers: Vec<Arc<Provider>>,
    /// The model to start with, `id` or `provider/id`; else the user has to
    /// choose one.
    pub model: Option<String>,
    /// Instructions ahead of the conversation.
    pub system: String,
    /// Tokens from which on an idle conversation is summed up before the
    /// provider's cache forgets it; 0: never, and nothing else is asked of
    /// the provider meanwhile.
    pub compact: u64,
}

/// The least a provider has in its cache of a conversation, in tokens.
const LEAST: u64 = 512;

/// The least worth to keep there while nobody says anything,
const WORTH: u64 = 10_000;
/// and for how long. (To read a prompt from the cache costs from a tenth to a
/// fortieth of writing it anew; at Anthropic it takes six times.)
const WARM: Duration = Duration::from_mins(30);

/// The longest response to that worth reading.
const MAX_WARMED: u64 = 1 << 20;

/// What to do when nothing else happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Idle {
    /// Have the provider keep its cache.
    Warm,
    /// Sum the conversation up.
    Compact,
}

/// A turn under way.
struct Running {
    turn: Turn<World>,
    /// It sums the conversation up, so many tokens of it.
    compacting: Option<u64>,
}

/// What happens in a turn.
pub(crate) enum News {
    /// The model has heard what was said meanwhile, but for what is
    /// [`waiting`](Chat::waiting).
    Heard,
    /// The conversation has this now, of which all was told.
    Added(Message),
    Event(Event),
}

type Warming = os::BoxFuture<'static, Result<llm::Usage, llm::Error>>;

/// Another model, or another way to use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// Let this one answer: `id` or `provider/id`.
    Model(String),
    /// Let it think this hard (as it likes, if left out).
    Effort(Option<String>),
}

/// Why the model stays what it is.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Kept {
    /// There is none, or no provider for it.
    None,
    /// So many tokens are in the provider's cache; reading them again costs
    /// this, if known.
    Cached(u64, Option<u64>),
}

/// The conversation and everything it runs on.
pub(crate) struct Chat {
    world: World,
    /// What the agent starts with, until there is one.
    config: agent::Config,
    pub(crate) models: Models,
    /// `None` until a model is chosen.
    agent: Option<Agent>,
    turn: Option<Running>,
    /// Where the last turn begins in the log.
    begin: usize,
    /// Where those begin that a user did, and with what.
    turns: Vec<(usize, String)>,
    /// Since when a request to keep the cache is under way.
    warming: Option<(rt::Instant, Warming)>,
    /// What those took, and what is not in the log any more.
    aside: Usage,
    /// When the last turn ended.
    ended: Option<rt::Instant>,
    /// Until the line to the server is let go.
    linger: Option<rt::Sleep>,
    /// See [`Config::compact`].
    compact: u64,
    /// Writes it down, where there is a place for that.
    pub(crate) keeper: Option<Keeper>,
}

impl fmt::Debug for Chat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chat")
            .field("agent", &self.agent)
            .field("busy", &self.is_busy())
            .finish_non_exhaustive()
    }
}

impl Chat {
    pub(crate) fn new(
        config: Config,
        client: net::Client,
        mut tools: Vec<Box<dyn Tool>>,
        subs: Option<sub::Tools>,
    ) -> Self {
        let spent = Arc::default();
        tools.push(Box::new(sub::Agents {
            client: client.clone(),
            tools: subs,
            spent: Arc::clone(&spent),
        }));
        let mut chat = Self {
            config: agent::Config {
                system: config.system,
                tools: tools.iter().map(|t| t.spec().clone()).collect(),
            },
            world: World {
                client,
                tools,
                spent,
                sent: None,
                asked: None,
                line: Arc::default(),
            },
            models: Models::new(config.providers),
            agent: None,
            turn: None,
            begin: 0,
            turns: Vec::new(),
            warming: None,
            aside: Usage::default(),
            ended: None,
            linger: None,
            compact: config.compact,
            keeper: None,
        };
        if let Some(model) = &config.model {
            // (Without a provider there is no model, and the user hears it.)
            let _ = chat.select(model, true);
        }
        chat
    }

    /// Go on with this conversation, with the model it was had with if there
    /// still is a provider for it.
    pub(crate) fn resume(&mut self, loaded: Loaded) -> Result<(), String> {
        if let Some((name, effort)) = loaded.model
            && self.select(&name, true).is_ok()
            && let Some(agent) = &mut self.agent
        {
            let model = agent.model().clone();
            agent.set_model(agent::Model { effort, ..model });
        }
        let Some(agent) = &mut self.agent else {
            return Err(self.no_model());
        };
        let turn = |&at: &usize| {
            let texts: Vec<&str> = texts(&loaded.log[at]).collect();
            (at, texts.join("\n"))
        };
        self.turns = loaded.turns.iter().map(turn).collect();
        *agent = Agent::resume(agent.model().clone(), loaded.config, loaded.log);
        self.begin = agent.log().len();
        self.keeper = Some(loaded.keeper);
        // (What it took is only known of what is left.)
        self.aside.more = true;
        Ok(())
    }

    /// What it is called on disk.
    pub(crate) fn saved(&self) -> Option<store::Id> {
        self.keeper.as_ref().and_then(Keeper::id)
    }

    /// Whether something was said that is not written down.
    pub(crate) fn is_unsaved(&self) -> bool {
        self.keeper.is_some() && self.agent.as_ref().is_some_and(Agent::is_fresh)
    }

    /// Write down what is new; or why that failed: then nothing is any more.
    pub(crate) fn save(&mut self, title: &str) -> Result<(), String> {
        let (Some(agent), Some(keeper)) = (&mut self.agent, &mut self.keeper) else {
            return Ok(());
        };
        let model = agent.model();
        let name = format!("{}/{}", model.provider.name, model.id);
        let model = (name, model.effort.clone());
        let turns = &self.turns;
        let begins = |at| turns.binary_search_by_key(&at, |(at, _)| *at).is_ok();
        let saved = keeper.save(agent, model, title, begins);
        if cfg!(debug_assertions) && saved.is_ok() {
            keeper.check(agent);
        }
        saved.map_err(|e| {
            self.keeper = None;
            e.to_string()
        })
    }

    /// Who answers, and how.
    pub(crate) fn model(&self) -> proto::Model {
        let Some(m) = self.agent.as_ref().map(Agent::model) else {
            return proto::Model::default();
        };
        proto::Model {
            name: Some(format!("{}/{}", m.provider.name, m.id)),
            effort: m.effort.clone(),
        }
    }

    /// The efforts it is known to take, least first.
    pub(crate) fn efforts(&self) -> Vec<String> {
        let model = self.agent.as_ref().map(Agent::model);
        let efforts = model.and_then(|m| m.provider.facts(&m.id).efforts);
        let efforts = efforts.unwrap_or_default();
        efforts.names().map(str::to_owned).collect()
    }

    /// What to do about there being no model.
    pub(crate) fn no_model(&self) -> String {
        if self.models.providers().is_empty() {
            "no provider: set an API key first".to_owned()
        } else {
            proto::Model::default().to_string()
        }
    }

    /// Do that from the next request on. If it makes a cache useless, only
    /// when `sure`.
    pub(crate) fn change(&mut self, to: &Change, sure: bool) -> Result<(), Kept> {
        match to {
            Change::Model(name) => self.select(name, sure),
            Change::Effort(level) => {
                let model = self.agent.as_ref().ok_or(Kept::None)?.model().clone();
                let effort = level.clone();
                self.set_model(agent::Model { effort, ..model }, sure)
            }
        }
    }

    /// Let `name` (`id` or `provider/id`) answer. It keeps the effort if it
    /// takes it ([`Provider::takes`]).
    fn select(&mut self, name: &str, sure: bool) -> Result<(), Kept> {
        let current = self.agent.as_ref().map(Agent::model);
        let Some((provider, model)) = self.models.resolve(name, current.map(|m| &m.provider))
        else {
            return Err(Kept::None);
        };
        let effort = current.and_then(|m| m.effort.clone());
        let long = provider.facts(&model.id).price.and_then(|p| p.long);
        let model = agent::Model {
            effort: effort.filter(|e| provider.takes(&model.id, e)),
            window: model.window,
            id: model.id,
            max_output: model.max_output,
            dear: long.map(|long| long.over),
            provider,
        };
        if self.agent.is_none() {
            self.agent = Some(Agent::new(model, std::mem::take(&mut self.config)));
            return Ok(());
        }
        self.set_model(model, sure)
    }

    fn set_model(&mut self, to: agent::Model, sure: bool) -> Result<(), Kept> {
        let cached = self.cached();
        let agent = self.agent.as_mut().ok_or(Kept::None)?;
        let now = agent.model();
        let same = Arc::ptr_eq(&now.provider, &to.provider)
            && (&now.id, &now.effort) == (&to.id, &to.effort);
        if !same {
            if cached > 0 && !sure {
                return Err(Kept::Cached(cached, to.provider.reading(&to.id, cached)));
            }
            self.world.sent = None;
            self.warming = None;
        }
        agent.set_model(to);
        Ok(())
    }

    /// Until when the provider has what the last request said in its cache.
    fn expires(&self) -> Option<rt::Instant> {
        Some(self.world.sent? + self.keeps()?)
    }

    /// How long it keeps that: as a reply of its own said, else as is known.
    fn keeps(&self) -> Option<Duration> {
        keeps(self.replies(), &self.agent.as_ref()?.model().provider)
    }

    /// The part of the log the model gets to see.
    fn seen(&self) -> &[Message] {
        self.agent.as_ref().map_or(&[], Agent::context)
    }

    /// How many tokens of the conversation the provider still has in its
    /// cache, as far as it said.
    fn cached(&self) -> u64 {
        // (Where nobody knows for how long: still.)
        let gone = self.expires().is_some_and(|at| at <= rt::now());
        if gone || self.world.sent.is_none() {
            return 0;
        }
        // (What another provider had is of no use to this one.)
        let to = self.agent.as_ref().map(|a| &a.model().provider);
        let last = self.replies().next_back();
        let last = last.filter(|r| to.is_some_and(|to| r.is_from(to)));
        let cached = last.map_or(0, |r| r.usage.cached + r.usage.written);
        if cached < LEAST { 0 } else { cached }
    }

    /// The replies the model gets to see.
    fn replies(&self) -> impl DoubleEndedIterator<Item = &Reply> {
        self.seen().iter().filter_map(|m| match m {
            Message::Assistant(reply) => Some(&**reply),
            _ => None,
        })
    }

    /// How long the conversation was that is summed up now: the summary is a
    /// reply to all of it.
    fn summed_up(&self) -> u64 {
        let Some(agent) = &self.agent else {
            return 0;
        };
        let before = agent.log().len() - agent.context().len();
        match agent.log()[..before].last() {
            Some(Message::Assistant(reply)) => reply.usage.input,
            _ => 0,
        }
    }

    /// Input tokens of the last request that said: about how long the
    /// conversation is. Just summed up, it is guessed from the text.
    pub(crate) fn context(&self) -> u64 {
        let mut known = self.replies().rev().map(|r| r.usage.input);
        known.find(|&n| n > 0).unwrap_or_else(|| {
            let text = self.seen().iter().map(|m| match m {
                Message::User(parts) => parts.iter().map(size).sum(),
                _ => 0,
            });
            text.sum::<usize>() as u64 / 4
        })
    }

    /// Sum the conversation up.
    pub(crate) fn compact(&mut self, focus: Option<&str>) -> Result<(), String> {
        if self.replies().next().is_none() {
            return Err("nothing to compact yet".to_owned());
        }
        let from = self.context();
        if let Some(agent) = &mut self.agent {
            self.begin = agent.log().len();
            self.warming = None;
            self.linger = None;
            self.turn = Some(Running {
                turn: Turn::compact(agent, &mut self.world, focus),
                compacting: Some(from),
            });
        }
        Ok(())
    }

    /// What to do if nothing else happens, and when: shortly before the
    /// provider's cache forgets the conversation, as it is read cheaply until
    /// then. For a while it is kept there, for whoever comes back soon; then
    /// a long one is summed up. `None`: that is not worth it.
    pub(crate) fn idle(&self) -> Option<(rt::Instant, Idle)> {
        if self.compact == 0 || self.warming.is_some() {
            return None;
        }
        // During a turn, only while tools run: the next request will come.
        let busy = self.is_busy();
        if busy && !matches!(self.seen().last(), Some(Message::Assistant(_))) {
            return None;
        }
        // (That looks through the replies.)
        if self.cached() == 0 {
            return None;
        }
        let context = self.context();
        let model = self.agent.as_ref()?.model();
        let ahead = self.keeps()? / 10;
        let at = self.expires()? - ahead;
        let warms = model.provider.warms && model.provider.protocol.warms(&model.id);
        if warms && context >= WORTH && at < self.world.asked? + WARM {
            return Some((at, Idle::Warm));
        }
        // (Not under the eyes of who reads a reply that took long.)
        let compacts = !busy && context >= self.compact && at >= self.ended? + ahead;
        compacts.then_some((at, Idle::Compact))
    }

    /// Have the provider keep its cache.
    pub(crate) fn warm(&mut self) {
        let Some(agent) = &self.agent else {
            return;
        };
        let (client, provider) = (self.world.client.clone(), &agent.model().provider);
        let (Some(request), provider) = (agent.warm(), Arc::clone(provider)) else {
            self.world.sent = None;
            return;
        };
        let warming = async move { provider.warmed(&fetch(&client, request, MAX_WARMED).await?) };
        self.warming = Some((rt::now(), Box::pin(warming)));
    }

    /// Whether it did, once that is known. (If not, it is left alone.)
    pub(crate) fn poll_warm(&mut self, cx: &mut Context<'_>) {
        if let Some((since, warming)) = &mut self.warming
            && let Poll::Ready(done) = warming.as_mut().poll(cx)
        {
            // (The turn may have asked again.)
            let asked = self.world.asked.filter(|asked| asked > since);
            self.world.sent = asked.or(done.is_ok().then_some(*since));
            self.warming = None;
            if let Ok(usage) = done {
                add(&mut self.aside, usage);
            }
        }
    }

    /// The turn is over: whoever answers right away finds the line open.
    fn linger(&mut self) {
        let open = line::lock(&self.world.line).is_open();
        self.linger = open.then(|| rt::sleep(line::LINGER));
    }

    /// Let go of it when that is over.
    pub(crate) fn poll_linger(&mut self, cx: &mut Context<'_>) {
        if let Some(linger) = &mut self.linger
            && Pin::new(linger).poll(cx).is_ready()
        {
            self.linger = None;
            line::lock(&self.world.line).hang_up();
        }
    }

    /// Ask what models there are, unless that is known. Whether an answer is
    /// on its way.
    pub(crate) fn discover(&mut self) -> bool {
        self.models.discover(&self.world.client)
    }

    /// Forget the conversation (and stop the turn).
    pub(crate) fn clear(&mut self) {
        self.turn = None;
        self.warming = None;
        self.aside = Usage::default();
        *self.spent() = Usage::default();
        self.begin = 0;
        self.turns.clear();
        if let Some(agent) = &mut self.agent {
            agent.clear();
        }
        if let Some(keeper) = &mut self.keeper {
            keeper.clear();
        }
    }

    /// What each turn of the conversation began with.
    pub(crate) fn turns(&self) -> impl Iterator<Item = &str> {
        self.turns.iter().map(|(_, text)| &**text)
    }

    /// Go back to before turn `nth`; what it began with, if there is one.
    pub(crate) fn rewind(&mut self, nth: usize) -> Option<String> {
        let begin = self.turns.get(nth)?.0;
        self.warming = None;
        // (It was paid for.)
        self.aside = sum(self.aside, self.count(begin));
        self.agent.as_mut()?.rewind(begin);
        self.begin = begin;
        let (_, text) = self.turns.drain(nth..).next()?;
        Some(text)
    }

    /// Have `fresh` come as far. What it took so far stays with this one.
    pub(crate) fn fork(&self, fresh: Self) -> Self {
        let mut chat = Self {
            agent: self.agent.as_ref().map(|a| a.fork(agent::CANCELLED)),
            begin: self.begin,
            turns: self.turns.clone(),
            compact: self.compact,
            keeper: self.keeper.as_ref().map(Keeper::fork),
            config: self.config.clone(),
            ..fresh
        };
        chat.models = Models::new(self.models.providers().to_vec());
        (chat.world.sent, chat.world.asked) = (self.world.sent, self.world.asked);
        chat
    }

    /// One that a tool of another has.
    pub(crate) fn sub(agent: Agent, client: net::Client, tools: Vec<Box<dyn Tool>>) -> Self {
        Self {
            agent: Some(agent),
            ..Self::new(Config::default(), client, tools, None)
        }
    }

    /// What the model said last.
    pub(crate) fn last_reply(&self) -> String {
        self.replies()
            .next_back()
            .map_or_else(String::new, Reply::text)
    }

    /// What subagents took in this turn.
    fn spent(&self) -> MutexGuard<'_, Usage> {
        self.world
            .spent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Load the OS's network stack, unless it is.
    pub(crate) fn warm_up(&self) {
        self.world.client.warm_up();
    }

    /// Whether a turn is under way.
    pub(crate) fn is_busy(&self) -> bool {
        self.turn.is_some()
    }

    /// Say `texts`. `false`: there is no model to say it to.
    /// `news`: no user did.
    pub(crate) fn start<'a>(&mut self, texts: impl Iterator<Item = &'a str>, news: bool) -> bool {
        self.cancel();
        let spent = std::mem::take(&mut *self.spent());
        let Some(agent) = &mut self.agent else {
            return false;
        };
        self.aside = sum(self.aside, spent);
        self.linger = None;
        self.begin = agent.log().len();
        let texts: Vec<&str> = texts.collect();
        if !news {
            self.turns.push((self.begin, texts.join("\n")));
        }
        let content = texts.into_iter().map(Part::from).collect();
        self.warming = None;
        self.turn = Some(Running {
            turn: Turn::start(agent, &mut self.world, content),
            compacting: None,
        });
        true
    }

    /// What a tool has to say that nobody waits for.
    pub(crate) fn poll_news(&self, cx: &mut Context<'_>) -> Poll<String> {
        let mut tools = self.world.tools.iter();
        let news = tools.find_map(|tool| match tool.poll_news(cx) {
            Poll::Ready(news) => Some(news),
            Poll::Pending => None,
        });
        news.map_or(Poll::Pending, Poll::Ready)
    }

    /// Say `text` as soon as the turn under way can take it.
    pub(crate) fn steer(&mut self, text: &str) {
        if let Some(agent) = &mut self.agent {
            agent.steer(text.into());
        }
    }

    /// Take back what it did not take yet.
    pub(crate) fn unsteer(&mut self) {
        if let Some(agent) = &mut self.agent {
            agent.unsteer();
        }
    }

    /// How many of those texts it did not take yet.
    pub(crate) fn waiting(&self) -> usize {
        self.agent.as_ref().map_or(0, Agent::waiting)
    }

    /// The next thing that happens in the turn; pending without one. (A turn
    /// that was to sum up ends with [`Event::Compacted`].)
    pub(crate) fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<News> {
        let (Some(Running { turn, compacting }), Some(agent)) = (&mut self.turn, &mut self.agent)
        else {
            return Poll::Pending;
        };
        let event = std::task::ready!(turn.poll_next(agent, &mut self.world, cx));
        match &event {
            agent::Event::Calling(name) => {
                if let Some(tool) = self.world.tool(name) {
                    tool.expect();
                }
            }
            agent::Event::Retrying { .. } | agent::Event::Done(_) => self.world.settle(),
            _ => {}
        }
        if let agent::Event::Done(outcome) = &event {
            let compacting = *compacting;
            self.turn = None;
            self.ended = Some(rt::now());
            self.linger();
            if let Some(from) = compacting {
                // Once is enough, however it went.
                self.world.sent = None;
                if *outcome == Outcome::Finished {
                    let to = self.context();
                    return Poll::Ready(News::Event(Event::Compacted { from, to }));
                }
            }
        }
        Poll::Ready(self.told(event))
    }

    /// `event` as front ends hear of it.
    fn told(&self, event: agent::Event) -> News {
        use agent::Event as E;
        News::Event(match event {
            E::Heard => return News::Heard,
            E::Added(message) => return News::Added(message),
            E::Text(text) => Event::Text { text },
            E::Thinking(text) => Event::Thinking { text },
            E::Calling(name) => Event::Calling { name },
            E::Started { nth, name, input } => Event::Started {
                nth: nth as u64,
                title: self.title(&name, &input),
            },
            E::Output { nth, text } => Event::Output {
                nth: nth as u64,
                text,
            },
            E::Finished { nth, error } => Event::Finished {
                nth: nth as u64,
                error,
            },
            E::Compacting => Event::Shortening,
            E::Compacted => Event::Compacted {
                from: self.summed_up(),
                to: self.context(),
            },
            E::Retrying { wait, error } => Event::Retrying {
                wait: wait.as_millis() as u64,
                error: error.to_string(),
            },
            E::Done(outcome) => Event::Done {
                error: verdict(&outcome),
                usage: self.turn_usage(),
            },
        })
    }

    /// Stop the turn; what was said stays said.
    pub(crate) fn cancel(&mut self) {
        if let (Some(running), Some(agent)) = (self.turn.take(), &mut self.agent) {
            running.turn.cancel(agent);
            self.world.settle();
            self.linger();
            if running.compacting.is_some() {
                self.world.sent = None;
            }
        }
    }

    /// What a call to tool `name` is about, for the user.
    pub(crate) fn title(&self, name: &str, input: &str) -> String {
        let tool = self.world.tool(name);
        tool.map_or_else(String::new, |t| t.title(input))
    }

    /// Tokens of the turn that ran last.
    pub(crate) fn turn_usage(&self) -> Usage {
        sum(self.count(self.begin), *self.spent())
    }

    /// Those of all turns, and what was asked between them.
    pub(crate) fn usage(&self) -> Usage {
        let turns = self.count(0);
        sum(sum(turns, self.aside), *self.spent())
    }

    fn count(&self, begin: usize) -> Usage {
        let log = self.agent.as_ref().map_or(&[][..], |a| a.log());
        let mut total = Usage::default();
        for m in log.get(begin..).unwrap_or_default() {
            if let Message::Assistant(reply) = m {
                add(&mut total, reply.usage);
                // (Nobody told all that one cut off took.)
                total.more |= reply.stop == Stop::Unfinished;
            }
        }
        total
    }

    /// Assert the conversation's invariants.
    pub(crate) fn check(&self) {
        if let Some(agent) = &self.agent {
            agent.check();
            // (The last events may still wait when the agent is done.)
            assert!(
                !agent.is_busy() || self.turn.is_some(),
                "a turn has an owner"
            );
        }
    }
}

/// Both.
pub(crate) fn sum(a: Usage, b: Usage) -> Usage {
    Usage {
        input: a.input + b.input,
        cached: a.cached + b.cached,
        output: a.output + b.output,
        cost: a.cost + b.cost,
        more: a.more || b.more,
    }
}

/// How long `to` keeps a prompt in its cache: as the last of its `replies`
/// that said so, else as is known.
fn keeps<'a>(
    replies: impl DoubleEndedIterator<Item = &'a Reply>,
    to: &llm::Provider,
) -> Option<Duration> {
    let said = replies.rev().filter(|r| r.is_from(to));
    said.into_iter().find_map(|r| r.usage.keeps).or(to.keeps)
}

pub(crate) fn add(total: &mut Usage, usage: llm::Usage) {
    total.input += usage.input;
    total.cached += usage.cached;
    total.output += usage.output;
    total.cost += usage.cost.unwrap_or(0);
    total.more |= usage.cost.is_none();
}

/// Bytes of text.
pub(crate) fn size(part: &Part) -> usize {
    match part {
        Part::Text(text) => text.len(),
        _ => 0,
    }
}

/// Why a turn did not end well.
fn verdict(outcome: &Outcome) -> Option<String> {
    Some(match outcome {
        Outcome::Finished => return None,
        Outcome::Length => "stopped: the reply reached its length limit".to_owned(),
        Outcome::Refused(why) if why.is_empty() => "the model declined".to_owned(),
        Outcome::Refused(why) => format!("the model declined: {why}"),
        Outcome::Stopped(why) => format!("stopped: {why}"),
        Outcome::Failed(error) => format!("error: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::Provider;

    #[test]
    fn what_a_provider_says_of_its_cache_is_its_own() {
        let hour = Duration::from_hours(1);
        let (claude, gpt) = (Provider::anthropic("k"), Provider::openai("k"));
        let mut reply = Reply {
            protocol: claude.protocol.about().name,
            server: claude.base.clone(),
            ..Reply::default()
        };
        reply.usage.keeps = Some(hour);
        let silent = Reply::default();
        let all = [reply, silent];
        assert_eq!(keeps(all.iter(), &claude), Some(hour));
        assert_eq!(keeps(all.iter(), &gpt), gpt.keeps);
        assert_ne!(gpt.keeps, Some(hour));
    }
}
