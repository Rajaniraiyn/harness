//! The agent loop as a stream: [`Agent`] configures, [`Turn`] runs.

use std::{
    fmt,
    num::NonZeroU32,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use futures_core::Stream;

use crate::agent::{
    BoxStream, Bytes, CallId, Content, Conversation, Delta, Error, Message, ModelRequest, Provider,
    Role, StopReason, Text, Tool, ToolCall, ToolResult, ToolSpec, Usage,
};

/// A provider, its tools and the loop's limits. Cheap to clone and share.
#[derive(Clone)]
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<[Arc<dyn Tool>]>,
    max_steps: NonZeroU32,
    max_tokens: NonZeroU32,
    workdir: Arc<Path>,
}

impl Agent {
    /// An agent over `provider` with no tools, 32 steps per turn, 8192 tokens per step and
    /// the process's current directory as the tools' working directory.
    #[must_use]
    pub fn new(provider: impl Provider + 'static) -> Self {
        Self {
            provider: Arc::new(provider),
            tools: Arc::from(Vec::new()),
            max_steps: const { NonZeroU32::new(32).expect("32 is not zero") },
            max_tokens: const { NonZeroU32::new(8192).expect("8192 is not zero") },
            workdir: Arc::from(Path::new(".")),
        }
    }

    /// Offers one more tool to the model.
    #[must_use]
    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        let mut tools = self.tools.to_vec();
        tools.push(Arc::new(tool));
        self.tools = tools.into();
        self
    }

    /// Bounds the model steps of one turn.
    #[must_use]
    pub fn max_steps(mut self, n: NonZeroU32) -> Self {
        self.max_steps = n;
        self
    }

    /// Bounds the tokens the model may generate in one step.
    #[must_use]
    pub fn max_tokens(mut self, n: NonZeroU32) -> Self {
        self.max_tokens = n;
        self
    }

    /// Sets the directory tools run against; relative paths resolve from the process's
    /// current directory when a tool runs.
    #[must_use]
    pub fn workdir(mut self, dir: impl Into<Arc<Path>>) -> Self {
        self.workdir = dir.into();
        self
    }

    /// Starts a turn: appends `input` to `conversation` and runs the model (and tools) until
    /// the answer is complete.
    ///
    /// Nothing happens until the [`Turn`] is polled.
    #[must_use]
    pub fn turn(&self, mut conversation: Conversation, input: Message) -> Turn {
        let committed = conversation.messages.len();
        conversation.messages.push(input);
        Turn {
            agent: self.clone(),
            conversation,
            committed,
            state: State::Requesting,
            waker: None,
        }
    }
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("tools", &self.tools.len())
            .field("max_steps", &self.max_steps)
            .field("max_tokens", &self.max_tokens)
            .field("workdir", &self.workdir)
            .finish_non_exhaustive()
    }
}

/// The answer to a [`TurnEvent::Approve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a decision is exactly allow or deny"
)]
pub enum Decision {
    /// Run the tool call.
    Allow,
    /// Do not run it; the model is told it was denied.
    Deny,
}

/// One event of a running [`Turn`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum TurnEvent {
    /// A fragment of the answer text.
    Text(Text),
    /// A fragment of the model's reasoning.
    Thinking(Text),
    /// A tool call awaits [`Turn::decide`]; the turn stalls until every such call is decided.
    Approve(ToolCall),
    /// An approved (or approval-free) tool call started running.
    ToolStarted(CallId),
    /// A chunk of live output from a running tool call.
    ToolOutput(CallId, Bytes),
    /// A tool call finished; this is the result the model will see.
    ToolDone(ToolResult),
    /// Tokens used by the step that just ended.
    Usage(Usage),
    /// The turn is complete, for this reason. The last event.
    Done(StopReason),
}

/// [`Turn::decide`] named a call that is not awaiting a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

impl fmt::Display for Stale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no such tool call is awaiting a decision")
    }
}

impl std::error::Error for Stale {}

/// A running turn: a `'static + Send` stream of [`TurnEvent`]s, spawnable anywhere.
///
/// The turn owns its [`Conversation`] and appends only completed steps. Dropping it cancels
/// everything in flight (requests, tools, children) **and drops the conversation with it**.
/// To cancel and keep the history, call [`Turn::into_conversation`] instead: it returns the
/// history as of the last completed step, so a cancelled turn leaves it valid (the input and
/// the partial answer are dropped together).
///
/// After an `Err` or [`TurnEvent::Done`] the stream is fused and yields `None`.
pub struct Turn {
    agent: Agent,
    conversation: Conversation,
    /// Length of `conversation.messages` as of the last completed step.
    committed: usize,
    state: State,
    /// The waker of the task that last polled the turn and got `Pending`; [`Turn::decide`]
    /// wakes it.
    waker: Option<Waker>,
}

enum State {
    /// The first poll starts the model step.
    Requesting,
    /// Deltas of one step arrive.
    Streaming {
        stream: BoxStream<'static, Result<Delta, Error>>,
        step: Step,
    },
    /// The step is committed; `Usage` is yielded next, then `Done`.
    Finishing { usage: Usage, reason: StopReason },
    /// Only `Done` remains.
    Ending(StopReason),
    /// Fused.
    Done,
}

/// The assistant message under assembly; consecutive fragments merge into one block.
#[derive(Default)]
struct Step {
    content: Vec<Content>,
    text: String,
    thinking: String,
    signature: Option<Text>,
}

impl Step {
    fn push_text(&mut self, fragment: &str) {
        self.flush_thinking();
        self.text.push_str(fragment);
    }

    fn push_thinking(&mut self, fragment: &str) {
        self.flush_text();
        self.thinking.push_str(fragment);
    }

    fn flush_text(&mut self) {
        if !self.text.is_empty() {
            self.content
                .push(Content::Text(Text::from(std::mem::take(&mut self.text))));
        }
    }

    fn flush_thinking(&mut self) {
        if !self.thinking.is_empty() || self.signature.is_some() {
            self.content.push(Content::Thinking {
                text: Text::from(std::mem::take(&mut self.thinking)),
                signature: self.signature.take(),
            });
        }
    }

    fn finish(mut self) -> Vec<Content> {
        self.flush_thinking();
        self.flush_text();
        self.content
    }
}

impl Turn {
    /// Answers a [`TurnEvent::Approve`] for the call `id`.
    ///
    /// A successful answer wakes the task that last polled the turn (the waker saved by
    /// `poll_next` when it returned `Pending`), so an approval given from another task or a UI
    /// callback cannot leave the turn stalled.
    ///
    /// # Errors
    ///
    /// [`Stale`] if no call with that id is awaiting a decision (unknown, already decided, or
    /// the turn has moved on).
    #[expect(
        clippy::unused_self,
        reason = "Phase 0: U14 looks the id up in the Approving state"
    )]
    pub fn decide(&mut self, id: &CallId, decision: Decision) -> Result<(), Stale> {
        // Phase 0 turns never reach an approval state, so no id can be pending yet.
        Err(Stale)
    }

    /// Wakes the task that last polled the turn, if it is parked.
    #[expect(dead_code, reason = "U14: decide wakes it")]
    fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker.wake_by_ref();
        }
    }

    /// Cancels the turn and returns the history as of the last completed step.
    ///
    /// For a finished turn that is the input plus the answer; for a cancelled one it is the
    /// conversation as it was before [`Agent::turn`], without the input or any partial answer.
    #[must_use]
    pub fn into_conversation(mut self) -> Conversation {
        self.conversation.messages.truncate(self.committed);
        self.conversation
    }

    /// The conversation in progress: it includes the pending input and any completed steps,
    /// and is **not** a valid resting history until the turn is done.
    #[must_use]
    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }
}

impl Stream for Turn {
    type Item = Result<TurnEvent, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                State::Requesting => {
                    let specs: Vec<ToolSpec> =
                        this.agent.tools.iter().map(|t| t.spec().clone()).collect();
                    let stream = this.agent.provider.stream(ModelRequest::new(
                        &this.conversation,
                        &specs,
                        this.agent.max_tokens,
                    ));
                    this.state = State::Streaming {
                        stream,
                        step: Step::default(),
                    };
                }
                State::Streaming { stream, step } => {
                    let delta = match stream.as_mut().poll_next(cx) {
                        Poll::Pending => {
                            match &mut this.waker {
                                Some(waker) => waker.clone_from(cx.waker()),
                                slot @ None => *slot = Some(cx.waker().clone()),
                            }
                            return Poll::Pending;
                        }
                        Poll::Ready(None) => {
                            this.state = State::Done;
                            return Poll::Ready(Some(Err(Error::Decode(
                                "stream ended without stop",
                            ))));
                        }
                        Poll::Ready(Some(Err(error))) => {
                            this.state = State::Done;
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Ready(Some(Ok(delta))) => delta,
                    };
                    match delta {
                        Delta::Text(text) => {
                            step.push_text(&text);
                            return Poll::Ready(Some(Ok(TurnEvent::Text(text))));
                        }
                        Delta::Thinking(text) => {
                            step.push_thinking(&text);
                            return Poll::Ready(Some(Ok(TurnEvent::Thinking(text))));
                        }
                        Delta::ThinkingSignature(signature) => step.signature = Some(signature),
                        Delta::Stop {
                            reason: StopReason::ToolUse,
                            ..
                        }
                        | Delta::ToolCallStart { .. }
                        | Delta::ToolCallInput { .. } => {
                            todo!("U14: tool steps (Approving, Tools)")
                        }
                        Delta::Stop { reason, usage } => {
                            let content = std::mem::take(step).finish();
                            this.conversation.messages.push(Message {
                                role: Role::Assistant,
                                content,
                            });
                            this.committed = this.conversation.messages.len();
                            this.state = State::Finishing { usage, reason };
                        }
                    }
                }
                State::Finishing { usage, reason } => {
                    let (usage, reason) = (*usage, reason.clone());
                    this.state = State::Ending(reason);
                    return Poll::Ready(Some(Ok(TurnEvent::Usage(usage))));
                }
                State::Ending(reason) => {
                    let reason = reason.clone();
                    this.state = State::Done;
                    return Poll::Ready(Some(Ok(TurnEvent::Done(reason))));
                }
                State::Done => return Poll::Ready(None),
            }
        }
    }
}

impl fmt::Debug for Turn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turn")
            .field("messages", &self.conversation.messages.len())
            .field("committed", &self.committed)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, task::Waker};

    use super::*;
    use crate::agent::echo::{Echo, Queue};

    fn assert_send_static<T: Send + 'static>() {}
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_unpin<T: Unpin>() {}

    #[test]
    fn auto_traits() {
        assert_send_static::<Turn>();
        assert_send_static::<Agent>();
        assert_send_sync::<Agent>();
        assert_unpin::<Turn>();
    }

    fn next(turn: &mut Turn) -> Option<Result<TurnEvent, Error>> {
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(turn).poll_next(&mut cx) {
            Poll::Ready(item) => item,
            Poll::Pending => panic!("the test providers are always ready"),
        }
    }

    fn history() -> Conversation {
        let mut conversation = Conversation::new(Text::from_static("system"));
        conversation
            .messages
            .push(Message::user(Text::from_static("before")));
        conversation
            .messages
            .push(Message::assistant(Text::from_static("earlier")));
        conversation
    }

    fn hi() -> Message {
        Message::user(Text::from_static("hi"))
    }

    /// Streams one text fragment, then ends without a stop.
    struct Truncated;

    impl Provider for Truncated {
        fn stream(&self, _: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
            let items = VecDeque::from([Ok(Delta::Text(Text::from_static("part")))]);
            Box::pin(Queue(items))
        }
    }

    #[test]
    fn echo_turn_streams_text_usage_done() {
        let mut turn = Agent::new(Echo).turn(history(), hi());
        assert_eq!(
            next(&mut turn).unwrap().unwrap(),
            TurnEvent::Text(Text::from_static("hi"))
        );
        assert_eq!(
            next(&mut turn).unwrap().unwrap(),
            TurnEvent::Usage(Usage::default())
        );
        assert_eq!(
            next(&mut turn).unwrap().unwrap(),
            TurnEvent::Done(StopReason::EndTurn)
        );
        assert!(next(&mut turn).is_none());
        assert!(next(&mut turn).is_none());

        let conversation = turn.into_conversation();
        assert_eq!(conversation.messages.len(), 4);
        assert_eq!(conversation.messages[2], hi());
        assert_eq!(
            conversation.messages[3],
            Message::assistant(Text::from_static("hi"))
        );
    }

    #[test]
    fn cancelled_turn_returns_the_original_history() {
        let turn = Agent::new(Echo).turn(history(), hi());
        assert_eq!(turn.conversation().messages.len(), 3);
        assert_eq!(turn.into_conversation(), history());

        let mut turn = Agent::new(Echo).turn(history(), hi());
        assert!(matches!(next(&mut turn), Some(Ok(TurnEvent::Text(_)))));
        assert_eq!(turn.into_conversation(), history());
    }

    #[test]
    fn stream_without_stop_is_a_decode_error() {
        let mut turn = Agent::new(Truncated).turn(history(), hi());
        assert!(matches!(next(&mut turn), Some(Ok(TurnEvent::Text(_)))));
        assert!(matches!(
            next(&mut turn),
            Some(Err(Error::Decode("stream ended without stop")))
        ));
        assert!(next(&mut turn).is_none());
        assert_eq!(turn.into_conversation(), history());
    }

    #[test]
    fn decide_on_an_unknown_id_is_stale() {
        let mut turn = Agent::new(Echo).turn(history(), hi());
        let id = CallId::new(Text::from_static("nope"));
        assert_eq!(turn.decide(&id, Decision::Allow), Err(Stale));
    }
}
