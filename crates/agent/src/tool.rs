use alloc::borrow::ToOwned as _;
use alloc::boxed::Box;
use alloc::string::String;
use core::task::{Context, Poll};

use llm::ToolResult;

use crate::drive::{Progress, Running};

/// A tool as a value: what a [`Host`](crate::Host) keeps a list of. Local
/// commands, MCP servers and subagents all fit behind it.
pub trait Tool: Send + Sync {
    /// What the model is told about it. It must not change during a
    /// conversation.
    fn spec(&self) -> &llm::Tool;

    /// The model is writing a call to it: what takes long to begin may do so.
    fn expect(&self) {}

    /// The reply is over: what waits for a call that did not come may go.
    fn settle(&self) {}

    /// Start it on `input`, a JSON object. An input it cannot use is
    /// answered with an error the model can act on ([`Ready`]).
    fn start(&self, input: &str) -> Box<dyn Running + Send>;

    /// What `input` asks for, in a line for the user.
    fn title(&self, input: &str) -> String {
        input.to_owned()
    }

    /// Something the model did not ask for just now but has to hear: a
    /// command it left in the background ended. Ready once for each; to be
    /// polled again until it is not.
    fn poll_news(&self, _: &mut Context<'_>) -> Poll<String> {
        Poll::Pending
    }
}

/// A tool that is done as soon as it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ready(Option<ToolResult>);

impl Ready {
    /// With this answer.
    pub fn new(result: ToolResult) -> Self {
        Self(Some(result))
    }
}

impl Running for Ready {
    fn poll_progress(&mut self, _: &mut Context<'_>) -> Poll<Progress> {
        self.0
            .take()
            .map_or(Poll::Pending, |r| Poll::Ready(Progress::Done(r)))
    }
}

impl<T: Running + ?Sized> Running for Box<T> {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        (**self).poll_progress(cx)
    }
}
