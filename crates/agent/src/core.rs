use alloc::borrow::ToOwned as _;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
use core::time::Duration;

use llm::{
    Block, Call, Delta, Error, Message, Part, Prompt, Provider, Reply, Request, Stop, Stream, Tool,
    ToolResult,
};

/// How often a request is sent again after a passing failure: for two minutes,
/// if the server does not say how long to wait.
pub const MAX_RETRIES: u32 = 8;
/// How often in a row a reply that ran into its output limit is continued.
pub const MAX_LENGTHS: u32 = 3;
/// How often in a row the same calls may have the same results before the
/// model is told,
const SAME: usize = 5;
/// and before the turn ends.
const MAX_SAME: usize = 10;
/// The longest a server may make us wait.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// What the model reads about a tool call the user stopped.
pub const CANCELLED: &str = "The user cancelled this.";
/// And about one that was under way when the program ended.
const LOST: &str = "The program ended before this was done.";
/// What the model is asked in order to [`compact`](Agent::compact).
const COMPACT: &str = "\
Pause the work and sum up this conversation. Your summary takes its place: you \
will go on with nothing but that, so write it for yourself. If the conversation \
begins with an earlier summary, carry over everything in it that still matters. \
Use these headings, and say so where there is nothing:
Goal: what the user wants, in their own words where the wording matters, and \
which of it is done.
Rules: what the user corrected, ruled out or wants done a certain way.
Decisions: what was decided, and why.
Files: every file you changed or made, and how; others you will need.
Findings: what would take work to find again: names, commands, errors, \
numbers, exactly as they are.
Failed: what was tried and did not work.
Next: where the work stands, and the next step.
Leave out what no longer matters, and never repeat passwords or keys. Call no \
tools; answer with the summary alone.";
/// Behind a reply the connection cut.
pub const CUT: &str = "The connection broke there; calls you were making were not run. Go on from \
where your text stops.";
/// Behind one that reached the output limit.
pub const LENGTH: &str = "Your reply ran into its output limit; calls you were making were not run. \
Go on from where your text stops, writing less at a time.";
/// Said once the same calls had the same results [`SAME`] times.
const AGAIN: &str = "You made the same calls several times now, and nothing changed. Try \
something else, or say what is in the way.";
/// Ahead of what is left of a conversation that was too long even to be
/// summed up.
const LEFT: &str = "The conversation so far was too long to read. This is how it began:";
/// Bytes left of a tool's result that was too long, at first and then.
const RESULTS: [usize; 2] = [8 << 10, 1 << 10];
/// Bytes of the last of such a conversation that stay.
const LAST: usize = 16 << 10;
/// Behind the summary, in the middle of a turn.
const GO_ON: &str = "Go on with the work from there.";
/// What a picture counts for, in bytes of text.
const PICTURE: usize = 5_000;
/// Ahead of the summary.
const COMPACTED: &str = "The conversation so far, summed up by you to make room:";
/// Ahead of that, or [`LEFT`], where the conversation is kept.
const KEPT: &str = "All that was said is still in this file, a line of JSON for each message. \
Search there for what is missing here: ";

/// Which model answers, where, and how.
#[derive(Clone, Debug)]
pub struct Model {
    /// The server.
    pub provider: Arc<Provider>,
    /// The model's id there.
    pub id: String,
    /// The most tokens it generates, if known.
    pub max_output: Option<u64>,
    /// The most tokens it reads, if known.
    pub window: Option<u64>,
    /// How long a prompt may be, in tokens, before each of them costs more.
    pub dear: Option<u64>,
    /// How hard it thinks; its default if `None`.
    pub effort: Option<String>,
}

impl Model {
    /// From how many tokens on the conversation is summed up. All of it is
    /// read again with every request, and read worse the longer it is, so
    /// that is well before the window ends where that is large.
    pub fn full(&self) -> u64 {
        const ENOUGH: u64 = 100_000;
        let most = |limit: u64, percent: u64| limit.saturating_mul(percent) / 100;
        // (Where nobody knows, the server says when it is too much.)
        let full = self.window.map_or(ENOUGH, |window| {
            (window / 4).max(ENOUGH).min(most(window, 80))
        });
        self.dear.map_or(full, |dear| full.min(most(dear, 90)))
    }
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

/// What an entry of the log is there for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "whoever keeps the log keeps all")]
pub enum Role {
    /// It is part of the conversation.
    Said,
    /// The conversation begins there: all before it is summed up in it.
    Summary,
    /// It was only to get that summary.
    Aside,
}

/// A conversation and where it stands. See the crate docs.
#[derive(Debug)]
pub struct Agent {
    config: Config,
    model: Model,
    log: Vec<Message>,
    /// Where in the log the conversation begins for the model, now (the last)
    /// and earlier: what came before is summed up there.
    starts: Vec<usize>,
    /// The reply under way is that summary; what asks for it is the log's
    /// last entry until then.
    compacting: Option<Next>,
    /// Said during the turn, for the next request.
    waiting: Vec<Part>,
    /// How many replies in a row ran into their output limit.
    lengths: u32,
    state: State,
    /// So much of the log is as it was when [`Agent::fresh`] told.
    told: usize,
    /// Where else the conversation is to be found.
    history: Option<String>,
}

impl Agent {
    /// A new conversation.
    pub fn new(model: Model, config: Config) -> Self {
        Self {
            config,
            model,
            log: Vec::new(),
            starts: Vec::new(),
            compacting: None,
            waiting: Vec::new(),
            lengths: 0,
            state: State::Idle,
            told: 0,
            history: None,
        }
    }

    /// A conversation that was had before; `log` begins with what the model
    /// gets to see. Calls nobody answered are answered now.
    pub fn resume(model: Model, config: Config, mut log: Vec<Message>) -> Self {
        let told = log.len();
        if let Some(Message::Assistant(reply)) = log.last() {
            let lost = reply.calls().map(|_| ToolResult::error(LOST));
            let lost: Vec<_> = lost.collect();
            if !lost.is_empty() {
                log.push(Message::Tools(lost));
            }
        }
        Self {
            log,
            told,
            ..Self::new(model, config)
        }
    }

    /// The conversation is also kept in this file: a summary says so.
    pub fn set_history(&mut self, file: String) {
        self.history = Some(file);
    }

    /// What the conversation is had with.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The part of the log that is new or changed since the last time, for
    /// whoever keeps it. (All after its beginning was new, or is gone.)
    pub fn fresh(&mut self) -> Range<usize> {
        // (The last entry may only ask for a summary.)
        let end = self.log.len() - usize::from(self.is_compacting());
        let begin = self.told.min(end);
        self.told = end;
        begin..end
    }

    /// Whether there is any.
    pub fn is_fresh(&self) -> bool {
        self.told < self.log.len() - usize::from(self.is_compacting())
    }

    /// What entry `at` of the log is there for.
    pub fn role(&self, at: usize) -> Role {
        let asks = |m: &Message| {
            matches!(m, Message::User(parts)
                if matches!(&parts[..], [Part::Text(t)] if t.starts_with(COMPACT)))
        };
        if self.starts.contains(&at) {
            Role::Summary
        } else if asks(&self.log[at]) || at > 0 && asks(&self.log[at - 1]) {
            Role::Aside
        } else {
            Role::Said
        }
    }

    /// Everything said so far.
    pub fn log(&self) -> &[Message] {
        &self.log
    }

    /// The part of the log the model gets to see.
    pub fn context(&self) -> &[Message] {
        &self.log[self.start()..]
    }

    /// Where in the log that begins.
    pub(crate) fn start(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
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
        self.starts = Vec::new();
        self.told = 0;
        self.history = None;
        self.compacting = None;
        self.waiting = Vec::new();
        self.state = State::Idle;
    }

    /// Go back to when the log had `to` entries, which is where a turn began
    /// (ending the turn, if any): what came after was never said.
    pub fn rewind(&mut self, to: usize) {
        self.cancel();
        self.log.truncate(to);
        self.told = self.told.min(to);
        self.starts.retain(|&start| start < to);
    }

    /// Another conversation, with nothing said, that is had like this one.
    #[must_use]
    pub fn anew(&self) -> Self {
        Self::new(self.model.clone(), self.config.clone())
    }

    /// Another conversation that has come as far as this one (without the
    /// turn under way, if any). `answer`: to the calls that still run here.
    #[must_use]
    pub fn fork(&self, answer: &str) -> Self {
        let mut fork = Self {
            log: self.log.clone(),
            starts: self.starts.clone(),
            told: self.told,
            history: self.history.clone(),
            ..self.anew()
        };
        if let State::Running(slots) = &self.state {
            let result = |s: &Option<ToolResult>| {
                let result = s.clone();
                result.unwrap_or_else(|| ToolResult::ok(answer))
            };
            let results = slots.iter().map(result).collect();
            fork.log.push(Message::Tools(results));
        }
        if self.is_compacting() {
            fork.log.pop();
        }
        fork
    }

    /// Say something: the turn begins. A turn still under way is cancelled.
    pub fn prompt(&mut self, content: Vec<Part>) -> Step {
        self.cancel();
        self.lengths = 0;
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

    /// Whether the conversation, with `more`, is [as long as it should
    /// get](Model::full): the last reply says how much there was, the rest is guessed.
    /// (Without a reply since the last summary, another would not help.)
    fn is_full(&self, more: &[Part]) -> bool {
        let mut new = size(more) + size(&self.waiting);
        for message in self.context().iter().rev() {
            match message {
                Message::Assistant(reply) if reply.usage.input > 0 => {
                    let known = reply.usage.input + reply.usage.output;
                    // (Code has fewer bytes to a token than prose.)
                    return known + new as u64 / 3 > self.model.full();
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
        if error.too_long
            && let Some(step) = self.too_long()
        {
            return step;
        }
        if error.transient && retries < MAX_RETRIES {
            // What was said is not said again; it goes on from there.
            let said = |b: &Block| matches!(b, Block::Text { text, .. } if !text.trim().is_empty());
            if !self.is_compacting() && reply.content.iter().any(said) {
                self.interrupted(reply);
            }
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
            State::Waiting { retries } => {
                if self.is_cut() && !self.is_compacting() {
                    self.log.push(Message::user(CUT));
                }
                self.send(retries + 1)
            }
            _ => Step::Done(Outcome::Stopped("out of turn".to_owned())),
        }
    }

    /// Whether the last thing said is a reply that was cut.
    fn is_cut(&self) -> bool {
        matches!(self.log.last(), Some(Message::Assistant(r)) if r.stop == Stop::Unfinished)
    }

    /// The model cannot read that much: ask with less. `None`: there is no
    /// less.
    fn too_long(&mut self) -> Option<Step> {
        // It reads less than it was thought to: less than this.
        let known = self.context().iter().rev().find_map(|m| match m {
            Message::Assistant(r) if r.usage.input > 0 => Some(r.usage.input + r.usage.output),
            _ => None,
        });
        if let Some(known) = known {
            self.model.window = Some(self.model.window.map_or(known, |w| w.min(known)));
        }
        if self.is_compacting() {
            let goes_on = matches!(self.compacting, Some(Next::GoOn(_)));
            self.not_compacted();
            if !goes_on {
                return None;
            }
        } else if RESULTS.iter().any(|&most| self.cut_results(most)) {
            return Some(self.send(0));
        }
        if self.context().len() < 2 {
            return None;
        }
        let left = self.left();
        self.starts.push(self.log.len());
        self.log.push(Message::user(left));
        Some(self.send(0))
    }

    /// Cut the results the model did not see yet to `most` bytes of text.
    /// (Those it did see are part of what its reasoning is bound to.) Whether
    /// that changed any.
    fn cut_results(&mut self, most: usize) -> bool {
        let seen = |m: &Message| matches!(m, Message::Assistant(_));
        let new = self.log.iter().rposition(seen).map_or(0, |at| at + 1);
        let mut cut = false;
        for message in &mut self.log[new..] {
            let Message::Tools(results) = message else {
                continue;
            };
            for part in results.iter_mut().flat_map(|r| &mut r.content) {
                if let Part::Text(text) = part
                    // (With room for the line that says so.)
                    && text.len() > most + 100
                {
                    *text = ends(text, most);
                    cut = true;
                }
            }
        }
        if cut {
            self.told = self.told.min(new);
        }
        cut
    }

    /// How the conversation began and the last of it, as text.
    fn left(&self) -> String {
        let mut last = Vec::new();
        let mut size = 0;
        for message in self.context()[1..].iter().rev() {
            let text = ends(&said(message), RESULTS[1]);
            size += text.len();
            if size > LAST {
                break;
            }
            last.push(text);
        }
        let mut text = self.kept();
        text.push_str(LEFT);
        text.push_str("\n\n");
        text.push_str(&ends(&said(&self.context()[0]), RESULTS[0]));
        text.push_str("\n\nAnd this is the last of it:");
        for piece in last.iter().rev() {
            text.push_str("\n\n");
            text.push_str(piece);
        }
        text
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
        self.starts.push(self.log.len());
        let text = alloc::format!("{}{COMPACTED}\n\n{}", self.kept(), text.trim());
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

    /// Where the rest of the conversation is, ahead of a part of it.
    fn kept(&self) -> String {
        let file = self.history.as_ref();
        file.map_or_else(String::new, |f| alloc::format!("{KEPT}{f}\n\n"))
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
                    let why = alloc::format!("There is no tool named \"{}\".", call.name);
                    return Some(ToolResult::error(why));
                }
                call.object()
                    .is_none()
                    .then(|| ToolResult::error("INVALID_JSON: the input is not a JSON object."))
            })
            .collect();
        self.log.push(Message::Assistant(reply));
        if outcome == Outcome::Length && self.lengths < MAX_LENGTHS {
            self.lengths += 1;
            return self.go_on(alloc::vec![LENGTH.into()]);
        }
        self.lengths = 0;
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
        self.state = State::Idle;
        Some(match self.same() {
            MAX_SAME.. => Step::Done(Outcome::Stopped(
                "it made the same calls over and over".to_owned(),
            )),
            SAME => self.go_on(alloc::vec![AGAIN.into()]),
            _ => self.go_on(Vec::new()),
        })
    }

    /// How often in a row the model made the last calls and got the last
    /// results.
    fn same(&self) -> usize {
        let steps = self.context().iter().rev().filter(|m| !is_again(m));
        let steps = steps.map(|m| match m {
            Message::Assistant(reply) => Some((Some(reply), None)),
            Message::Tools(results) => Some((None, Some(results))),
            _ => None,
        });
        let mut steps = steps.map_while(|m| m);
        let mut next = || Some((steps.next()?.1?, steps.next()?.0?));
        let Some((results, reply)) = next() else {
            return 0;
        };
        let is_same = |(r, other): &(&Vec<ToolResult>, &Reply)| {
            let calls = |reply: &Reply| reply.calls().count();
            let mut pairs = reply.calls().zip(other.calls());
            calls(reply) == calls(other)
                && pairs.all(|(a, b)| (a.name, a.input) == (b.name, b.input))
                && *r == results
        };
        1 + core::iter::from_fn(next).take_while(is_same).count()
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

fn is_again(message: &Message) -> bool {
    matches!(message, Message::User(parts) if matches!(&parts[..], [Part::Text(t)] if t == AGAIN))
}

/// Whether the loop itself says that in the user's place.
pub fn is_note(text: &str) -> bool {
    [CUT, LENGTH, AGAIN, GO_ON].contains(&text)
}

/// What a message says, as text.
fn said(message: &Message) -> String {
    let mut text = String::new();
    let mut add = |more: &str| {
        if !text.is_empty() && !more.is_empty() {
            text.push('\n');
        }
        text.push_str(more);
    };
    let mut parts = |parts: &[Part]| {
        for part in parts {
            if let Part::Text(more) = part {
                add(more);
            }
        }
    };
    match message {
        Message::User(content) => parts(content),
        Message::Tools(results) => results.iter().for_each(|r| parts(&r.content)),
        Message::Assistant(reply) => {
            add(&reply.text());
            for call in reply.calls() {
                add(call.name);
                add(call.input);
            }
        }
        _ => {}
    }
    text
}

/// The start and the end of `text`, `most` bytes of it.
fn ends(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    let head = text.floor_char_boundary(most / 2);
    let tail = text.ceil_char_boundary(text.len() - most / 2);
    alloc::format!(
        "{}\n[\u{2026} {} bytes left out: too long to read \u{2026}]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

/// About how many bytes of text that is.
fn size(parts: &[Part]) -> usize {
    let size = |p: &Part| match p {
        Part::Text(text) => text.len(),
        _ => PICTURE,
    };
    parts.iter().map(size).sum()
}
