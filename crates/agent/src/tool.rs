use alloc::borrow::ToOwned as _;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use core::task::{Context, Poll};

use json::Decode;
use llm::ToolResult;

use crate::Agent;
use crate::drive::{Progress, Running};

/// A tool as a value: what a [`Host`](crate::Host) keeps a list of. Local
/// commands, MCP servers and subagents all fit behind it.
///
/// One of our own is a type for its input, which derives `Decode` and
/// `Schema`, and a function: [`begin`] and [`about`] do the rest.
pub trait Tool: Send + Sync {
    /// What the model is told about it. It must not change during a
    /// conversation.
    fn spec(&self) -> &llm::Tool;

    /// The model is writing a call to it: what takes long to begin may do so.
    fn expect(&self) {}

    /// The reply is over: what waits for a call that did not come may go.
    fn settle(&self) {}

    /// Start it on `input`, a JSON object, for `agent`. An input it cannot
    /// use is answered with an error the model can act on (see [`begin`]).
    fn start(&self, input: &str, agent: &Agent) -> Box<dyn Running + Send>;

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

/// Read `input` and `run` it. What goes wrong before anything runs is the
/// answer.
pub fn begin<I: for<'a> Decode<'a>, R: Running + Send + 'static>(
    input: &str,
    run: impl FnOnce(I) -> Result<R, String>,
) -> Box<dyn Running + Send> {
    let input = json::decode(input).map_err(|e| format!("bad input: {e}"));
    match input.and_then(run) {
        Ok(running) => Box::new(running),
        Err(why) => Box::new(Ready::new(ToolResult::error(why))),
    }
}

/// What a title is made of: the member of `input` that says what it is
/// about; all of it, if it cannot be read.
pub fn about<I: for<'a> Decode<'a>>(input: &str, member: impl FnOnce(I) -> String) -> String {
    json::decode(input).map_or_else(|_| input.to_owned(), member)
}

/// A tool that is done as soon as it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ready(Option<(ToolResult, String)>);

impl Ready {
    /// With this answer.
    pub fn new(result: ToolResult) -> Self {
        Self::shown(result, String::new())
    }

    /// With this answer, and something to show.
    pub fn shown(result: ToolResult, text: String) -> Self {
        Self(Some((result, text)))
    }
}

impl Running for Ready {
    fn poll_progress(&mut self, _: &mut Context<'_>) -> Poll<Progress> {
        self.0.take().map_or(Poll::Pending, |(result, text)| {
            Poll::Ready(Progress::Done(result, text))
        })
    }
}

impl<T: Running + ?Sized> Running for Box<T> {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        (**self).poll_progress(cx)
    }
}
