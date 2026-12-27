//! What the tests of both systems share.

use std::sync::Arc;
use std::task::Poll;

use agent::{Progress, Running, Tool};
use llm::ToolResult;

/// Start `input`, for no agent in particular.
pub(crate) fn start(tool: &dyn Tool, input: &str) -> Box<dyn Running + Send> {
    let model = agent::Model {
        provider: Arc::new(llm::Provider::anthropic("")),
        id: String::new(),
        max_output: None,
        window: None,
        dear: None,
        effort: None,
    };
    let agent = agent::Agent::new(model, agent::Config::default());
    tool.start(input, &agent)
}

/// Run `input`: what was shown, and the answer.
pub(crate) fn run_in(tool: &dyn Tool, input: &str) -> (String, ToolResult) {
    end(&mut *start(tool, input))
}

pub(super) fn end(job: &mut (dyn Running + Send)) -> (String, ToolResult) {
    let mut shown = String::new();
    rt::run(std::future::poll_fn(|cx| {
        loop {
            match std::task::ready!(job.poll_progress(cx)) {
                Progress::Output(text) => shown.push_str(&text),
                Progress::Done(result, text) => {
                    shown.push_str(&text);
                    return Poll::Ready((std::mem::take(&mut shown), result));
                }
            }
        }
    }))
}

pub(super) fn text(result: &ToolResult) -> &str {
    let [llm::Part::Text(text)] = &result.content[..] else {
        panic!("{result:?}");
    };
    text
}

pub(super) fn input(script: &str, more: &str) -> String {
    format!("{{\"command\":{}{more}}}", json::encode(script))
}

pub(super) fn var(name: &str, value: &str) -> proto::Var {
    proto::Var {
        name: name.into(),
        value: value.into(),
    }
}
