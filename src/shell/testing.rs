//! What the tests of both systems share.

use std::task::Poll;

use agent::{Progress, Running, Tool as _};
use llm::ToolResult;

use super::Shell;

/// Run `input`: what was shown, and the answer.
pub(super) fn run_in(shell: &Shell, input: &str) -> (String, ToolResult) {
    end(&mut *shell.start(input))
}

pub(super) fn end(job: &mut (dyn Running + Send)) -> (String, ToolResult) {
    let mut shown = String::new();
    rt::run(std::future::poll_fn(|cx| {
        loop {
            match std::task::ready!(job.poll_progress(cx)) {
                Progress::Output(text) => shown.push_str(&text),
                Progress::Done(result) => return Poll::Ready((shown.clone(), result)),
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
