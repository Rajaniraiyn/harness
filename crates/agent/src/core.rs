use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use llm::{
    Call, Delta, Error, Message, Part, Prompt, Provider, Reply, Request, Stop, Stream, Tool,
    ToolResult,
};

/// How often a request is sent again after a passing failure.
pub const MAX_RETRIES: u32 = 4;
/// The longest a server may make us wait.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// What the model reads about a tool call the user stopped.
pub const CANCELLED: &str = "The user cancelled this.";
/// What the model is asked in order to [`compact`](Agent::compact).
const COMPACT: &str = "\
Pause the work and sum up this conversation. Your summary takes its place: you \
will go on with nothing but that, so write it for yourself. It needs:
- what the user wants, in their own words where the wording matters, and which \
of it is done;
- what was decided and why, and what the user corrected or ruled out;
- what you learned that would take work to find again: files, names, commands, \
errors, numbers, exactly as they are;
- where the work stands, and the next step.
Leave out what no longer matters, and never repeat passwords or keys. Call no \
tools; answer with the summary alone.";
/// Behind the summary, in the middle of a turn.
const GO_ON: &str = "Go on with the work from there.";
/// What a picture counts for, in bytes of text.
const PICTURE: usize = 5_000;
/// Ahead of the summary.
const COMPACTED: &str = "The conversation so far, summed up by you to make room:";

/// Which model answers, where, and how.
#[derive(Clone, Debug)]
pub struct Model {
    /// The server.
    pub provider: Arc<Provider>,
    /// The model's id there.
    pub id: String,
    /// The most tokens it generates, if known.
    pub max_output: Option<u64>,
    /// The most tokens it reads, if known. Before the conversation gets there
    /// it is summed up.
    pub window: Option<u64>,
    /// How hard it thinks; its default if `None`.
    pub effort: Option<String>,
}

/// What stays the same for a whole conversation (changing it would void
/// the provider's cache and, for some models, their earlier thinking).
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Instructions ahead of the conversation.
    pub system: String,
    /// Tools on offer.
    pub tools: Vec<Tool>,
}

/// What to do next.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_enums,
    reason = "whoever drives the loop must handle every step"
)]
pub enum Step {
    /// Send this; report with [`Agent::bytes`] and [`Agent::ended`].
    Send(Request),
    /// The request failed but may work later: wait, then [`Agent::retry`].
    Wait(Duration, Error),
    /// Run the [`Agent::pending`] calls, at once if possible; report each
    /// with [`Agent::result`].
    Run,
    /// The turn is over.
    Done(Outcome),
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "hosts tell all of it")]
pub enum Outcome {
    /// The model had its say.
    Finished,
    /// It ran into its output limit.
    Length,
    /// It, or the provider, declined; why, if known.
    Refused(String),
    /// It stopped for another reason.
    Stopped(String),
    /// The request failed for good.
    Failed(Error),
}

#[derive(Debug)]
#[cfg_attr(
    target_pointer_width = "64",
    expect(clippy::large_enum_variant, reason = "there is one per conversation")
)]
enum State {
    Idle,
    /// A request is out; `retries` came before it.
    Calling {
        stream: Stream,
        retries: u32,
    },
    /// Until [`Agent::retry`].
    Waiting {
        retries: u32,
    },
    /// The last reply's calls run; one slot for each.
    Running(Vec<Option<ToolResult>>),
}

/// What a summary is for.
#[derive(Debug)]
enum Next {
    /// It is the turn.
    Stop,
    /// The turn goes on from it, with this said next (nothing: with what the
    /// model was about to do).
    GoOn(Vec<Part>),
}

/// A conversation and where it stands. See the crate docs.
#[derive(Debug)]
pub struct Agent {
    config: Config,
    model: Model,
    log: Vec<Message>,
    /// Where in the log the conversation begins for the model: what came
    /// before is summed up there.
    start: usize,
    /// The reply under way is that summary; what asks for it is the log's
    /// last entry until then.
    compacting: Option<Next>,
    /// Said during the turn, for the next request.
    waiting: Vec<Part>,
    state: State,
}

impl Agent {
    /// A new conversation.
    pub fn new(model: Model, config: Config) -> Self {
        Self {
            config,
            model,
            log: Vec::new(),
            start: 0,
            compacting: None,
            waiting: Vec::new(),
            state: State::Idle,
        }
    }

    /// Everything said so far.
    pub fn log(&self) -> &[Message] {
        &self.log
    }

    /// The part of the log the model gets to see.
    pub fn context(&self) -> &[Message] {
        &self.log[self.start..]
    }

    /// The model that answers next.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Let another model answer from the next request on; it reads the same
    /// conversation, whoever its provider is.
    pub fn set_model(&mut self, model: Model) {
        self.model = model;
    }

    /// Whether a turn is under way.
    pub fn is_busy(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Start over with an empty conversation (ending the turn, if any).
    pub fn clear(&mut self) {
        self.log = Vec::new();
        self.start = 0;
        self.compacting = None;
        self.waiting = Vec::new();
        self.state = State::Idle;
    }

    /// Say something: the turn begins. A turn still under way is cancelled.
    pub fn prompt(&mut self, content: Vec<Part>) -> Step {
        self.cancel();
        self.go_on(content)
    }

    /// Ask for the next reply, with this said before it, if anything. If that
    /// may be more than the model reads, it sums up first.
    fn go_on(&mut self, content: Vec<Part>) -> Step {
        if self.is_full(&content) {
            return self.sum_up(None, Next::GoOn(content));
        }
        if !content.is_empty() {
            self.log.push(Message::User(content));
        }
        self.send(0)
    }

    /// Whether the conversation, with `more`, takes most of what the model
    /// reads: the last reply says how much there was, the rest is guessed.
    /// (Without a reply since the last summary, another would not help.)
    fn is_full(&self, more: &[Part]) -> bool {
        let Some(window) = self.model.window else {
            return false;
        };
        let mut new = size(more) + size(&self.waiting);
        for message in self.context().iter().rev() {
            match message {
                Message::Assistant(reply) if reply.usage.input > 0 => {
                    let known = reply.usage.input + reply.usage.output;
                    // (Code has fewer bytes to a token than prose.)
                    return known + new as u64 / 3 > window / 100 * 85;
                }
                Message::User(parts) => new += size(parts),
                Message::Tools(results) => {
                    new += results.iter().map(|r| size(&r.content)).sum::<usize>();
                }
                _ => {}
            }
        }
        false
    }

    /// Whether a summary is being written.
    pub fn is_compacting(&self) -> bool {
        self.compacting.is_some()
    }

    /// Have the model sum the conversation up: a turn that calls no tools and
    /// shows nothing. If it ends well, the [`context`](Self::context) is the
    /// summary; else all is as before. `focus`: what to take care to keep.
    pub fn compact(&mut self, focus: Option<&str>) -> Step {
        self.cancel();
        self.sum_up(focus, Next::Stop)
    }

    fn sum_up(&mut self, focus: Option<&str>, next: Next) -> Step {
        let mut ask = COMPACT.to_owned();
        if let Some(focus) = focus {
            ask.push_str("\nThe user asks to take care of this: ");
            ask.push_str(focus);
        }
        self.log.push(Message::user(ask));
        self.compacting = Some(next);
        self.send(0)
    }

    /// Say something more while a turn is under way: the next request takes
    /// all there is along, after the results of the calls before it. What no
    /// request took when the turn ends is dropped, for whoever said it to
    /// begin another turn with ([`waiting`](Self::waiting) tells).
    pub fn steer(&mut self, content: Part) {
        self.waiting.push(content);
    }

    /// Take back what no request took yet.
    pub fn unsteer(&mut self) {
        self.waiting.clear();
    }

    /// How many pieces of [`steer`](Self::steer) no request took yet.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Body bytes of the response arrived, cut anywhere; `show` sees what
    /// they add. A returned step replaces the request.
    pub fn bytes(&mut self, bytes: &[u8], show: &mut dyn FnMut(Delta<'_>)) -> Option<Step> {
        let State::Calling { stream, .. } = &mut self.state else {
            return None;
        };
        let nothing = &mut |_: Delta<'_>| {};
        let show = if self.compacting.is_some() {
            nothing
        } else {
            show
        };
        match stream.push(bytes, show) {
            Err(e) => Some(self.ended(Some(e))),
            Ok(()) if stream.is_done() => Some(self.ended(None)),
            Ok(()) => None,
        }
    }

    /// The response is over, or failed with `error` at any point: no
    /// connection, a status other than 2xx ([`Error::status`]), a cut body.
    pub fn ended(&mut self, error: Option<Error>) -> Step {
        let state = core::mem::replace(&mut self.state, State::Idle);
        let State::Calling { stream, retries } = state else {
            self.state = state;
            return Step::Done(Outcome::Stopped("out of turn".to_owned()));
        };
        let error = error.or_else(|| stream.end().err());
        let reply = stream.into_reply();
        let Some(error) = error else {
            return self.replied(reply);
        };
        // Once something was said, asking again would say it twice.
        let silent = self.is_compacting() || reply.content.is_empty();
        if silent && error.transient && retries < MAX_RETRIES {
            let wait = error
                .retry_after
                .unwrap_or(Duration::from_millis(500 << retries));
            self.state = State::Waiting { retries };
            return Step::Wait(wait.min(MAX_WAIT), error);
        }
        self.interrupted(reply);
        Step::Done(Outcome::Failed(error))
    }

    /// The wait is over.
    pub fn retry(&mut self) -> Step {
        match self.state {
            State::Waiting { retries } => self.send(retries + 1),
            _ => Step::Done(Outcome::Stopped("out of turn".to_owned())),
        }
    }

    /// The calls whose results are still missing, each with its number. Their
    /// inputs are JSON objects.
    pub fn pending(&self) -> impl Iterator<Item = (usize, Call<'_>)> {
        let slots = match &self.state {
            State::Running(slots) => &slots[..],
            _ => &[],
        };
        let calls = match self.log.last() {
            Some(Message::Assistant(reply)) => Some(reply.calls()),
            _ => None,
        };
        calls
            .into_iter()
            .flatten()
            .zip(slots)
            .enumerate()
            .filter(|(_, (_, slot))| slot.is_none())
            .map(|(nth, (call, _))| {
                // Checked when the reply came.
                let input = call.object().unwrap_or("{}");
                (nth, Call { input, ..call })
            })
    }

    /// Call `nth` is done. The step comes with the last result. (A result
    /// nobody waits for is ignored.)
    pub fn result(&mut self, nth: usize, result: ToolResult) -> Option<Step> {
        let State::Running(slots) = &mut self.state else {
            return None;
        };
        let slot = slots.get_mut(nth).filter(|s| s.is_none())?;
        *slot = Some(result);
        self.answered()
    }

    /// Stop the turn. What was said stays in the log; calls without a result
    /// get one saying so.
    pub fn cancel(&mut self) {
        self.waiting.clear();
        if self.is_compacting() {
            self.state = State::Idle;
            return self.not_compacted();
        }
        match core::mem::replace(&mut self.state, State::Idle) {
            State::Idle | State::Waiting { .. } => {}
            State::Calling { stream, .. } => self.interrupted(stream.into_reply()),
            State::Running(slots) => {
                let results = slots
                    .into_iter()
                    .map(|s| s.unwrap_or_else(|| ToolResult::error(CANCELLED)))
                    .collect();
                self.log.push(Message::Tools(results));
            }
        }
    }

    /// Keep what there is of a reply that was cut. Whatever it was about to
    /// do, it did not get to say so.
    fn interrupted(&mut self, reply: Reply) {
        if self.is_compacting() {
            self.not_compacted();
        } else if !reply.content.is_empty() {
            self.log.push(Message::Assistant(Reply {
                stop: Stop::Unfinished,
                ..reply
            }));
        }
    }

    /// There is no summary: nobody asked for one. (What the user said, they
    /// said.)
    fn not_compacted(&mut self) {
        self.log.pop();
        if let Some(Next::GoOn(content)) = self.compacting.take()
            && !content.is_empty()
        {
            self.log.push(Message::User(content));
        }
    }

    /// The summary is here, unless this is none.
    fn compacted(&mut self, reply: Reply, outcome: Outcome) -> Step {
        let text = reply.text();
        if outcome != Outcome::Finished || text.trim().is_empty() || reply.calls().next().is_some()
        {
            self.not_compacted();
            return Step::Done(match outcome {
                Outcome::Finished => Outcome::Stopped("the model wrote no summary".to_owned()),
                outcome => outcome,
            });
        }
        self.log.push(Message::Assistant(reply));
        self.start = self.log.len();
        let text = alloc::format!("{COMPACTED}\n\n{}", text.trim());
        let mut summary = alloc::vec![Part::from(text)];
        let next = self.compacting.take();
        let goes_on = if let Some(Next::GoOn(content)) = next {
            if content.is_empty() {
                summary.push(GO_ON.into());
            }
            summary.extend(content);
            true
        } else {
            false
        };
        self.log.push(Message::User(summary));
        if goes_on {
            self.send(0)
        } else {
            Step::Done(outcome)
        }
    }

    fn send(&mut self, retries: u32) -> Step {
        if !self.waiting.is_empty() && !self.is_compacting() {
            let said = core::mem::take(&mut self.waiting);
            self.log.push(Message::User(said));
        }
        let provider = &self.model.provider;
        let request = provider.request(&self.asking(self.context()));
        self.state = State::Calling {
            stream: provider.stream(),
            retries,
        };
        Step::Send(request)
    }

    /// What to ask the model about `messages`.
    fn asking<'a>(&'a self, messages: &'a [Message]) -> Prompt<'a> {
        let most = self.model.max_output;
        Prompt {
            system: &self.config.system,
            tools: &self.config.tools,
            max_output: most.map_or(Prompt::MAX_OUTPUT, |n| n.min(Prompt::MAX_OUTPUT)),
            effort: self.model.effort.as_deref(),
            ..Prompt::new(&self.model.id, messages)
        }
    }

    /// The last request again, to no other end than that the provider keeps
    /// it in its cache: nothing comes of it here. `None`: there was none, or
    /// the provider does not offer this.
    pub fn warm(&self) -> Option<Request> {
        let provider = &self.model.provider;
        let [messages @ .., Message::Assistant(_)] = self.context() else {
            return None;
        };
        (provider.warms && provider.protocol.warms(&self.model.id)).then(|| {
            provider.request(&Prompt {
                warm: true,
                ..self.asking(messages)
            })
        })
    }

    /// A complete reply: run its tools, or hand the word back.
    fn replied(&mut self, reply: Reply) -> Step {
        let outcome = match &reply.stop {
            Stop::Length => Outcome::Length,
            Stop::Refused(why) => Outcome::Refused(why.clone()),
            Stop::Other(why) => Outcome::Stopped(why.clone()),
            _ => Outcome::Finished,
        };
        if self.is_compacting() {
            return self.compacted(reply, outcome);
        }
        // Calls that cannot be run are answered here.
        let slots: Vec<_> = reply
            .calls()
            .map(|call| {
                if !self.config.tools.iter().any(|t| t.name == call.name) {
                    let why = alloc::format!("There is no tool named {:?}.", call.name);
                    return Some(ToolResult::error(why));
                }
                call.object()
                    .is_none()
                    .then(|| ToolResult::error("INVALID_JSON: the input is not a JSON object."))
            })
            .collect();
        self.log.push(Message::Assistant(reply));
        if slots.is_empty() {
            return Step::Done(outcome);
        }
        self.state = State::Running(slots);
        self.answered().unwrap_or(Step::Run)
    }

    /// Ask again once every call has its result.
    fn answered(&mut self) -> Option<Step> {
        let State::Running(slots) = &mut self.state else {
            return None;
        };
        if slots.iter().any(Option::is_none) {
            return None;
        }
        let results = slots.drain(..).flatten().collect();
        self.log.push(Message::Tools(results));
        Some(self.go_on(Vec::new()))
    }

    /// Assert that the conversation is one a provider takes: each reply with
    /// calls is followed by as many results, and results come nowhere else.
    ///
    /// # Panics
    /// It is not.
    pub fn check(&self) {
        for (at, m) in self.log.iter().enumerate() {
            let next = self.log.get(at + 1);
            let answers = match next {
                Some(Message::Tools(r)) => r.len(),
                _ => 0,
            };
            let calls = match m {
                Message::Assistant(reply) => reply.calls().count(),
                _ => 0,
            };
            let running = match &self.state {
                State::Running(slots) if next.is_none() => slots.len(),
                _ => 0,
            };
            assert_eq!(calls, answers + running, "calls and results at {at}");
        }
        assert!(!matches!(self.context().first(), Some(Message::Tools(_))));
        assert!(!self.is_compacting() || self.is_busy(), "a summary to come");
    }
}

/// About how many bytes of text that is.
fn size(parts: &[Part]) -> usize {
    let size = |p: &Part| match p {
        Part::Text(text) => text.len(),
        _ => PICTURE,
    };
    parts.iter().map(size).sum()
}
