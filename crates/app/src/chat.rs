//! The conversation as both front ends use it: an [`agent::Agent`] on the
//! real network, the choice of model, and the models on offer.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Agent, Event, Host, Response, Running, Tool, Turn};
use llm::{Call, Error, Message, Part, Provider, Request, ToolResult, Usage};

/// Pages of a model list worth reading.
const MAX_PAGES: usize = 20;
/// The largest page.
const MAX_PAGE: u64 = 4 << 20;
/// How long a provider may take to list its models.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// Who answers, and how.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// The servers to choose from; the first is preferred.
    pub providers: Vec<Arc<Provider>>,
    /// The model to start with, `id` or `provider/id`; else the first
    /// provider's default.
    pub model: Option<String>,
    /// How hard to think (`low` … `max`); the model's default if `None`.
    pub effort: Option<String>,
    /// Instructions ahead of the conversation.
    pub system: String,
    /// A first message, sent before reading any input. Non-interactive:
    /// only it is answered, then the session ends.
    pub first_message: Option<String>,
}

type Pending<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The network and the tools, as an agent sees them.
struct World {
    client: net::Client,
    tools: Vec<Box<dyn Tool>>,
}

struct Bytes(net::BodyStream);

impl agent::Body for Bytes {
    type Chunk = bytes::Bytes;

    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<bytes::Bytes, Error>>> {
        self.0
            .poll_chunk(cx)
            .map(|chunk| chunk.map(|c| c.map_err(failed)))
    }
}

impl Host for World {
    type Sending = Pending<Result<Response<Bytes>, Error>>;
    type Body = Bytes;
    type Tool = Box<dyn Running + Send>;
    type Sleep = rt::Sleep;

    fn send(&mut self, request: Request) -> Self::Sending {
        let client = self.client.clone();
        Box::pin(async move {
            let response = send(&client, request).await?;
            Ok(Response {
                status: response.status.as_u16(),
                retry_after: response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.to_str())
                    .map(str::to_owned),
                body: Bytes(response.body),
            })
        })
    }

    fn call(&mut self, call: Call<'_>) -> Self::Tool {
        match self.tools.iter().find(|t| t.spec().name == call.name) {
            Some(tool) => tool.start(call.input),
            None => Box::new(agent::Ready::new(ToolResult::error("no such tool"))),
        }
    }

    fn sleep(&mut self, time: Duration) -> rt::Sleep {
        rt::sleep(time)
    }
}

async fn send(client: &net::Client, request: Request) -> Result<net::Response, Error> {
    let mut to = match request.body {
        Some(body) => net::Request::post(request.url).body(body.into_bytes()),
        None => net::Request::get(request.url),
    };
    for (name, value) in &request.headers {
        to = to.header(*name, value.as_str()).map_err(failed)?;
    }
    client.send(to).await.map_err(failed)
}

#[expect(clippy::needless_pass_by_value, reason = "it is what `map_err` passes")]
fn failed(e: net::NetError) -> Error {
    use net::NetError::{Invalid, Tls, Unsupported};
    Error {
        transient: !matches!(e, Invalid(_) | Tls(_) | Unsupported(_)),
        ..Error::network(e.to_string())
    }
}

/// A model on offer and who offers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    /// Index into the providers.
    provider: usize,
    pub(crate) model: llm::Model,
}

/// What a round of discovery found: models, and what went wrong.
pub(crate) type Found = (Vec<Offer>, Vec<String>);

/// The conversation and everything it runs on.
pub(crate) struct Chat {
    world: World,
    /// What the agent starts with (again after `/clear`).
    config: agent::Config,
    providers: Vec<Arc<Provider>>,
    /// `None` until a model is chosen.
    agent: Option<Agent>,
    turn: Option<Turn<World>>,
    /// Where the current turn starts in the log.
    begin: usize,
    offers: Vec<Offer>,
    listing: Option<Pending<Found>>,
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
                tools: tools.iter().map(|t| t.spec()).collect(),
                effort: config.effort.clone(),
            },
            world: World { client, tools },
            providers: config.providers.clone(),
            agent: None,
            turn: None,
            begin: 0,
            offers: Vec::new(),
            listing: None,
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

    /// `provider/model`, or what to do about there being none.
    pub(crate) fn model(&self) -> String {
        match &self.agent {
            Some(a) => format!("{}/{}", a.model().provider.name, a.model().id),
            None if self.providers.is_empty() => "no provider".to_owned(),
            None => "no model (choose one with /model)".to_owned(),
        }
    }

    /// Let `name` (`id` or `provider/id`) answer from the next request on.
    /// `false`: there is no provider to ask for it.
    pub(crate) fn select(&mut self, name: &str) -> bool {
        let Some((provider, model)) = self.resolve(name) else {
            return false;
        };
        let model = agent::Model {
            provider: Arc::clone(&self.providers[provider]),
            id: model.id,
            max_output: model.max_output,
        };
        match &mut self.agent {
            Some(agent) => agent.set_model(model),
            None => self.agent = Some(Agent::new(model, self.config.clone())),
        }
        true
    }

    /// Whom to ask for `name`: a model known to be on offer, else the
    /// provider it is prefixed with, else the one it sounds like, else the
    /// current one.
    fn resolve(&self, name: &str) -> Option<(usize, llm::Model)> {
        let current = self.agent.as_ref().and_then(|a| {
            let at = &a.model().provider;
            self.providers.iter().position(|p| Arc::ptr_eq(p, at))
        });
        let offers = self.offers.iter();
        let known = offers.filter(|o| o.model.id == name || self.full(o) == name);
        // Several may offer it: the current one first.
        if let Some(o) = known.min_by_key(|o| (Some(o.provider) != current, o.provider)) {
            return Some((o.provider, o.model.clone()));
        }
        let plain = |id: &str| llm::Model {
            id: id.to_owned(),
            ..llm::Model::default()
        };
        if let Some((provider, id)) = name.split_once('/')
            && let Some(i) = self.providers.iter().position(|p| p.name == provider)
        {
            return Some((i, plain(id)));
        }
        let sounds = |p: &Arc<Provider>| p.protocol.serves(name);
        let provider = (current.filter(|&i| sounds(&self.providers[i])))
            .or_else(|| self.providers.iter().position(sounds))
            .or(current)
            .or_else(|| (!self.providers.is_empty()).then_some(0))?;
        Some((provider, plain(name)))
    }

    /// `provider/id`.
    fn full(&self, offer: &Offer) -> String {
        format!("{}/{}", self.providers[offer.provider].name, offer.model.id)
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
        let tool = self.world.tools.iter().find(|t| t.spec().name == name);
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

    // ── models on offer ──────────────────────────────────────────────────

    /// Every model on offer, as `provider/id`, and what people call it.
    pub(crate) fn offers(&self) -> impl Iterator<Item = (String, &str)> {
        self.offers.iter().map(|o| (self.full(o), &*o.model.name))
    }

    /// Ask every provider for its models, at once, unless that is known or
    /// under way.
    pub(crate) fn discover(&mut self) {
        if self.offers.is_empty() && self.listing.is_none() {
            let client = self.world.client.clone();
            let lists = self.providers.iter().cloned().enumerate();
            let lists: Vec<_> = lists
                .map(|(i, p)| rt::spawn(list(client.clone(), i, p)))
                .collect();
            self.listing = Some(Box::pin(async move {
                let mut found = Found::default();
                for list in lists {
                    let (models, error) = list.await;
                    found.0.extend(models);
                    found.1.extend(error);
                }
                found
            }));
        }
    }

    /// The models are known; or, with what went wrong, some are not.
    pub(crate) fn poll_offers(&mut self, cx: &mut Context<'_>) -> Poll<Vec<String>> {
        let Some(listing) = &mut self.listing else {
            return Poll::Pending;
        };
        let (offers, errors) = std::task::ready!(listing.as_mut().poll(cx));
        self.listing = None;
        self.offers = offers;
        Poll::Ready(errors)
    }
}

/// All pages of `provider`'s models, and why some are missing.
async fn list(
    client: net::Client,
    index: usize,
    provider: Arc<Provider>,
) -> (Vec<Offer>, Option<String>) {
    let mut offers = Vec::new();
    let pages = async {
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let response = send(&client, provider.models(after.as_deref())).await?;
            let status = response.status;
            let body = response.bytes_limited(MAX_PAGE).await.map_err(failed)?;
            if !status.is_success() {
                return Err(Error::status(status.as_u16(), None, &body));
            }
            let page = provider.model_page(&body)?;
            offers.extend(page.models.into_iter().map(|model| Offer {
                provider: index,
                model,
            }));
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        Ok(())
    };
    let error = match rt::timeout(LIST_TIMEOUT, pages).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.message),
        Err(_) => Some("no answer".to_owned()),
    };
    (offers, error.map(|e| format!("{}: {e}", provider.name)))
}
