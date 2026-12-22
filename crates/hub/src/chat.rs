//! A conversation: an [`agent::Agent`] on the real network, and the choice
//! of model and effort.

use std::fmt;
use std::sync::Arc;
use std::task::{Context, Poll};

use agent::{Agent, Outcome, Tool, Turn};
use llm::{Message, Part, Provider, Reply, Stop};
use proto::{Event, Usage};

use crate::host::World;
use crate::models::Models;

/// Who answers, and how.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// The servers to choose from; the first is preferred.
    pub providers: Vec<Arc<Provider>>,
    /// The model to start with, `id` or `provider/id`; else the first
    /// provider's default.
    pub model: Option<String>,
    /// Instructions ahead of the conversation.
    pub system: String,
    /// Tokens from which on an idle conversation is summed up before the
    /// provider's cache forgets it; 0: never.
    pub compact: u64,
}

/// The least a provider has in its cache of a conversation, in tokens.
const LEAST: u64 = 512;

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
    turn: Option<Turn<World>>,
    /// Where the last turn begins in the log.
    begin: usize,
    /// The turn sums the conversation up, so many tokens of it.
    compacting: Option<u64>,
    /// When the last turn ended.
    ended: Option<rt::Instant>,
    /// See [`Config::compact`].
    compact: u64,
}

impl fmt::Debug for Chat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chat")
            .field("agent", &self.agent)
            .field("turn", &self.turn)
            .finish_non_exhaustive()
    }
}

impl Chat {
    pub(crate) fn new(config: &Config, client: net::Client, tools: Vec<Box<dyn Tool>>) -> Self {
        let mut chat = Self {
            config: agent::Config {
                system: config.system.clone(),
                tools: tools.iter().map(|t| t.spec().clone()).collect(),
            },
            world: World {
                client,
                tools,
                sent: None,
            },
            models: Models::new(config.providers.clone()),
            agent: None,
            turn: None,
            begin: 0,
            compacting: None,
            ended: None,
            compact: config.compact,
        };
        let model = config.model.as_deref().or_else(|| {
            let first = config.providers.first()?;
            first.default_model()
        });
        if let Some(model) = model {
            // (Without a provider there is no model, and the user hears it.)
            let _ = chat.select(model, true);
        }
        chat
    }

    /// Who answers, and how.
    pub(crate) fn model(&self) -> proto::Model {
        let Some(m) = self.agent.as_ref().map(Agent::model) else {
            return proto::Model::default();
        };
        let efforts = m.provider.protocol.efforts(&m.id);
        proto::Model {
            name: Some(format!("{}/{}", m.provider.name, m.id)),
            efforts: efforts.iter().map(|&e| e.to_owned()).collect(),
            effort: m.effort.clone(),
        }
    }

    /// What to do about there being no model.
    pub(crate) fn no_model(&self) -> String {
        if self.models.providers().is_empty() {
            "no provider: set an API key first".to_owned()
        } else {
            "no model (choose one with /model)".to_owned()
        }
    }

    /// Let `name` (`id` or `provider/id`) answer from the next request on.
    /// It keeps the effort if it is known to take it.
    pub(crate) fn select(&mut self, name: &str, sure: bool) -> Result<(), Kept> {
        let current = self.agent.as_ref().map(Agent::model);
        let Some((provider, model)) = self.models.resolve(name, current.map(|m| &m.provider))
        else {
            return Err(Kept::None);
        };
        let takes = provider.protocol.efforts(&model.id);
        let effort = current.and_then(|m| m.effort.clone());
        let model = agent::Model {
            effort: effort.filter(|e| takes.contains(&&**e)),
            id: model.id,
            max_output: model.max_output,
            provider,
        };
        if self.agent.is_none() {
            self.agent = Some(Agent::new(model, std::mem::take(&mut self.config)));
            return Ok(());
        }
        self.change(model, sure)
    }

    /// Let the model think this hard from the next request on (`None`: as
    /// it likes).
    pub(crate) fn set_effort(&mut self, effort: Option<String>, sure: bool) -> Result<(), Kept> {
        let model = self.agent.as_ref().ok_or(Kept::None)?.model().clone();
        self.change(agent::Model { effort, ..model }, sure)
    }

    /// Let `to` answer. If that makes a cache useless, only when `sure`.
    fn change(&mut self, to: agent::Model, sure: bool) -> Result<(), Kept> {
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
        }
        agent.set_model(to);
        Ok(())
    }

    /// Until when the provider has what the last request said in its cache.
    fn expires(&self) -> Option<rt::Instant> {
        let keeps = self.agent.as_ref()?.model().provider.keeps?;
        Some(self.world.sent? + keeps)
    }

    /// How many tokens of the conversation the provider still has in its
    /// cache, as far as it said.
    fn cached(&self) -> u64 {
        // (Where nobody knows for how long: still.)
        let gone = self.expires().is_some_and(|at| at <= rt::now());
        if gone || self.world.sent.is_none() {
            return 0;
        }
        let last = self.replies().next_back();
        let cached = last.map_or(0, |r| r.usage.cached + r.usage.written);
        if cached < LEAST { 0 } else { cached }
    }

    /// The replies the model gets to see.
    fn replies(&self) -> impl DoubleEndedIterator<Item = &Reply> {
        let seen = self.agent.as_ref().map_or(&[][..], Agent::context);
        seen.iter().filter_map(|m| match m {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        })
    }

    /// Input tokens of the last request that said: about how long the
    /// conversation is. Just summed up, it is guessed from the text.
    pub(crate) fn context(&self) -> u64 {
        let known = self.replies().rev().map(|r| r.usage.input);
        known.into_iter().find(|&n| n > 0).unwrap_or_else(|| {
            let seen = self.agent.as_ref().map_or(&[][..], Agent::context);
            let text = seen.iter().map(|m| match m {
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
            self.compacting = Some(from);
            self.turn = Some(Turn::compact(agent, &mut self.world, focus));
        }
        Ok(())
    }

    /// When to do that if nothing else happens: shortly before the
    /// provider's cache forgets the conversation, as it is read cheaply
    /// until then. `None`: that is not worth it.
    pub(crate) fn compacts_at(&self) -> Option<rt::Instant> {
        if self.compact == 0 || self.cached() == 0 || self.context() < self.compact {
            return None;
        }
        let ahead = self.agent.as_ref()?.model().provider.keeps? / 10;
        let at = self.expires()? - ahead;
        // Not under the eyes of who reads a reply that took long.
        (at >= self.ended? + ahead).then_some(at)
    }

    /// Ask what models there are, unless that is known. Whether an answer is
    /// on its way.
    pub(crate) fn discover(&mut self) -> bool {
        self.models.discover(&self.world.client)
    }

    /// Forget the conversation (and stop the turn).
    pub(crate) fn clear(&mut self) {
        self.turn = None;
        self.compacting = None;
        self.begin = 0;
        if let Some(agent) = &mut self.agent {
            agent.clear();
        }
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
    pub(crate) fn start<'a>(&mut self, texts: impl Iterator<Item = &'a str>) -> bool {
        self.cancel();
        let Some(agent) = &mut self.agent else {
            return false;
        };
        self.begin = agent.log().len();
        let content = texts.map(Part::from).collect();
        self.turn = Some(Turn::start(agent, &mut self.world, content));
        true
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

    /// The next thing that happens in the turn; pending without one. `None`:
    /// it took what was said meanwhile, but for what is
    /// [`waiting`](Self::waiting).
    pub(crate) fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let (Some(turn), Some(agent)) = (&mut self.turn, &mut self.agent) else {
            return Poll::Pending;
        };
        let event = std::task::ready!(turn.poll_next(agent, &mut self.world, cx));
        if let agent::Event::Done(outcome) = &event {
            self.turn = None;
            self.ended = Some(rt::now());
            if let Some(from) = self.compacting.take() {
                // Once is enough, however it went.
                self.world.sent = None;
                if *outcome == Outcome::Finished {
                    return Poll::Ready(Some(Event::Compacted {
                        from,
                        to: self.context(),
                        usage: self.turn_usage(),
                    }));
                }
            }
        }
        Poll::Ready(self.told(event))
    }

    /// `event` as front ends hear of it.
    fn told(&self, event: agent::Event) -> Option<Event> {
        use agent::Event as E;
        Some(match event {
            E::Heard => return None,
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
        if let (Some(turn), Some(agent)) = (self.turn.take(), &mut self.agent) {
            turn.cancel(agent);
            if self.compacting.take().is_some() {
                self.world.sent = None;
            }
        }
    }

    /// What a call to tool `name` is about, for the user.
    fn title(&self, name: &str, input: &str) -> String {
        let tool = self.world.tool(name);
        tool.map_or_else(String::new, |t| t.title(input))
    }

    /// Tokens of the turn that ran last.
    pub(crate) fn turn_usage(&self) -> Usage {
        self.count(self.begin)
    }

    /// Those of all turns.
    pub(crate) fn usage(&self) -> Usage {
        self.count(0)
    }

    fn count(&self, begin: usize) -> Usage {
        let log = self.agent.as_ref().map_or(&[][..], |a| a.log());
        let mut total = Usage::default();
        for m in log.get(begin..).unwrap_or_default() {
            if let Message::Assistant(reply) = m {
                total.input += reply.usage.input;
                total.cached += reply.usage.cached;
                total.output += reply.usage.output;
                total.cost += reply.usage.cost.unwrap_or(0);
                // (Nobody told all that one cut off took.)
                total.more |= reply.usage.cost.is_none() || reply.stop == Stop::Unfinished;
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

/// Bytes of text.
fn size(part: &Part) -> usize {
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
