//! Subagents: a tool that is another conversation, inside the turn that
//! asked for it. It has tools of its own and the same model; its last reply
//! is the answer. Dropping it stops it, like any tool.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use agent::{Agent, Progress, Ready, Running, Tool};
use json::{Decode, Schema};
use llm::ToolResult;
use proto::{Event, Usage};

use crate::chat::{Chat, sum};

/// What the model calls it.
pub(crate) const NAME: &str = "agent";
/// How many may be at work for one conversation.
const MOST: usize = 8;
/// What one hears that wants some of its own.
pub(crate) const NONE: &str = "an agent has none of its own: do it yourself";
/// What a fork reads as the result of the call that made it.
const FORKED: &str = "(This went to a copy of you.)";
/// Ahead of a fork's task.
const COPY: &str = "You are that copy, made for this task alone:";
/// Behind every task.
const REPORT: &str = "Nobody can answer questions. Whoever asked reads your last reply and \
nothing else: report what you found or did, and what did not work.";

/// Makes a subagent's own tools; or says why not.
pub(crate) type Tools = Arc<dyn Fn() -> Result<Vec<Box<dyn Tool>>, String> + Send + Sync>;

/// What the model passes.
#[derive(Decode, Schema)]
struct Input {
    /// What to do, and what to report.
    task: String,
    /// It knows this conversation; else only the task.
    fork: Option<bool>,
}

/// What the model is told of it.
pub(crate) fn spec() -> llm::Tool {
    llm::Tool {
        name: Cow::Borrowed(NAME),
        description: Cow::Borrowed(
            "Have another agent do a task and report. Its steps stay out of this conversation: \
             good for wide searches, reviews with a fresh eye, and separate tasks side by side \
             (in one reply). All work in the same directory: never let two change the same files.",
        ),
        schema: Cow::Borrowed(Input::SCHEMA),
    }
}

/// What a call asks for, for the user.
pub(crate) fn title(input: &str) -> String {
    let task = json::decode::<Input>(input).map_or_else(|_| input.to_owned(), |i| i.task);
    let line = task.trim().lines().next().unwrap_or_default();
    format!("agent: {line}")
}

/// Start one for `parent`, which pays into `spent`.
pub(crate) fn start(
    input: &str,
    parent: &Agent,
    client: &net::Client,
    tools: &Tools,
    spent: &Arc<Mutex<Usage>>,
) -> Box<dyn Running + Send> {
    let begun = || {
        let input = json::decode::<Input>(input).map_err(|e| format!("bad input: {e}"))?;
        // (Each has a copy, and so has the conversation.)
        if Arc::strong_count(spent) > MOST {
            return Err(format!("{MOST} agents are at work already"));
        }
        let (agent, task) = if input.fork == Some(true) {
            (parent.fork(FORKED), format!("{COPY} {}", input.task))
        } else {
            (parent.anew(), input.task)
        };
        let mut chat = Chat::sub(agent, client.clone(), tools()?);
        chat.start([&*task, REPORT].into_iter(), true);
        Ok(Sub {
            chat,
            spent: Arc::clone(spent),
        })
    };
    match begun() {
        Ok(sub) => Box::new(sub),
        Err(why) => Box::new(Ready::new(ToolResult::error(why))),
    }
}

struct Sub {
    chat: Chat,
    spent: Arc<Mutex<Usage>>,
}

impl Running for Sub {
    fn poll_progress(&mut self, cx: &mut Context<'_>) -> Poll<Progress> {
        loop {
            while let Poll::Ready(news) = self.chat.poll_news(cx) {
                self.chat.steer(&news);
            }
            let line = match ready!(self.chat.poll_event(cx)) {
                Some(Event::Started { title, .. }) => title,
                Some(Event::Finished { error, .. }) => match error {
                    Some(error) => format!("  {error}"),
                    None => continue,
                },
                Some(Event::Retrying { error, .. }) => error,
                Some(Event::Done { error, .. }) => {
                    let report = self.chat.last_reply();
                    let result = match error {
                        None if !report.trim().is_empty() => ToolResult::ok(report),
                        why => {
                            let why = why.as_deref().unwrap_or("it said nothing");
                            ToolResult::error(format!("[{why}]\n{report}"))
                        }
                    };
                    return Poll::Ready(Progress::Done(result));
                }
                _ => continue,
            };
            return Poll::Ready(Progress::Output(line + "\n"));
        }
    }
}

impl Drop for Sub {
    fn drop(&mut self) {
        self.chat.cancel();
        let mut spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        *spent = sum(*spent, self.chat.usage());
    }
}
