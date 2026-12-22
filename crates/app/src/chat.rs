//! The conversation as both front ends use it: an [`agent::Agent`] on the
//! real network, and the choice of model and effort.

use std::fmt;
use std::sync::Arc;
use std::task::{Context, Poll};

use agent::{Agent, Event, Tool, Turn};
use llm::{Message, Part, Provider, Usage};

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
    /// A first message, sent before reading any input. Non-interactive:
    /// only it is answered, then the session ends.
    pub first_message: Option<String>,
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
    /// Where the current turn starts in the log.
    begin: usize,
    warm: bool,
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
            world: World { client, tools },
            models: Models::new(config.providers.clone()),
            agent: None,
            turn: None,
            begin: 0,
            warm: false,
        };
        let model = config.model.as_deref().or_else(|| {
            let first = config.providers.first()?;
            first.protocol.default_model()
        });
        if let Some(model) = model {
            chat.select(model);
        }
        chat
    }

    /// `provider/model` and its effort if one is set, or what to do about
    /// there being no model.
    pub(crate) fn model(&self) -> String {
        match self.agent.as_ref().map(Agent::model) {
            Some(m) => {
                let effort = m.effort.as_ref();
                let effort = effort.map_or_else(String::new, |e| format!(" \u{b7} {e} effort"));
                format!("{}/{}{effort}", m.provider.name, m.id)
            }
            None if self.models.providers().is_empty() => "no provider".to_owned(),
            None => "no model (choose one with /model)".to_owned(),
        }
    }

    /// Let `name` (`id` or `provider/id`) answer from the next request on.
    /// It keeps the effort if it is known to take it. `false`: there is no
    /// provider to ask for it.
    pub(crate) fn select(&mut self, name: &str) -> bool {
        let current = self.agent.as_ref().map(Agent::model);
        let Some((provider, model)) = self.models.resolve(name, current.map(|m| &m.provider))
        else {
            return false;
        };
        let takes = provider.protocol.efforts(&model.id);
        let effort = current.and_then(|m| m.effort.clone());
        let model = agent::Model {
            effort: effort.filter(|e| takes.contains(&&**e)),
            id: model.id,
            max_output: model.max_output,
            provider,
        };
        match &mut self.agent {
            Some(agent) => agent.set_model(model),
            None => self.agent = Some(Agent::new(model, std::mem::take(&mut self.config))),
        }
        true
    }

    /// The efforts the model is known to take, least first, and the one set.
    pub(crate) fn efforts(&self) -> (&'static [&'static str], Option<&str>) {
        self.agent.as_ref().map_or((&[], None), |a| {
            let m = a.model();
            (m.provider.protocol.efforts(&m.id), m.effort.as_deref())
        })
    }

    /// Let the model think this hard from the next request on (`None`: as
    /// it likes). `false`: there is no model yet.
    pub(crate) fn set_effort(&mut self, effort: Option<&str>) -> bool {
        let Some(agent) = &mut self.agent else {
            return false;
        };
        let model = agent.model().clone();
        agent.set_model(agent::Model {
            effort: effort.map(str::to_owned),
            ..model
        });
        true
    }

    /// Ask what models there are, unless that is known.
    pub(crate) fn discover(&mut self) {
        self.models.discover(&self.world.client);
    }

    /// Forget the conversation (and stop the turn).
    pub(crate) fn clear(&mut self) {
        self.turn = None;
        if let Some(agent) = &mut self.agent {
            agent.clear();
        }
    }

    /// The user is up to something: load the OS's network stack while they
    /// type. (Earlier, it would delay the first frame, and take memory from
    /// sessions that never ask anything.)
    pub(crate) fn warm_up(&mut self) {
        if !std::mem::replace(&mut self.warm, true) {
            self.world.client.warm_up();
        }
    }

    /// Whether a turn is under way.
    pub(crate) fn is_busy(&self) -> bool {
        self.turn.is_some()
    }

    /// Say `text`. `false`: there is no model to say it to.
    pub(crate) fn start(&mut self, text: &str) -> bool {
        self.cancel();
        let Some(agent) = &mut self.agent else {
            return false;
        };
        self.begin = agent.log().len();
        self.turn = Some(Turn::start(agent, &mut self.world, vec![Part::from(text)]));
        true
    }

    /// The next thing that happens in the turn; pending without one.
    pub(crate) fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Event> {
        let (Some(turn), Some(agent)) = (&mut self.turn, &mut self.agent) else {
            return Poll::Pending;
        };
        let event = turn.poll_next(agent, &mut self.world, cx);
        if matches!(event, Poll::Ready(Event::Done(_))) {
            self.turn = None;
        }
        event
    }

    /// Stop the turn; what was said stays said.
    pub(crate) fn cancel(&mut self) {
        if let (Some(turn), Some(agent)) = (self.turn.take(), &mut self.agent) {
            turn.cancel(agent);
        }
    }

    /// What a call to tool `name` is about, for the user.
    pub(crate) fn title(&self, name: &str, input: &str) -> String {
        let tool = self.world.tool(name);
        tool.map_or_else(String::new, |t| t.title(input))
    }

    /// Tokens of the turn that ran last: the context as its last request
    /// had it, and all output.
    pub(crate) fn usage(&self) -> Usage {
        let log = self.agent.as_ref().map_or(&[][..], |a| a.log());
        let mut total = Usage::default();
        for m in log.get(self.begin..).unwrap_or_default() {
            if let Message::Assistant(reply) = m {
                total = Usage {
                    output: total.output + reply.usage.output,
                    ..reply.usage
                };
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
