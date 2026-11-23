//! An offline provider that echoes the last user message, or calls the tools it names.

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::agent::{
    BoxStream, CallId, Content, Delta, Error, ModelRequest, Provider, Role, StopReason, Text, Usage,
};

/// Echoes the last user message, so a harness runs end to end with no network and no model.
///
/// - **Text.** The text of the last user message comes back as one [`Delta::Text`], then the
///   step stops with [`StopReason::EndTurn`].
/// - **Tool calls.** Every line of that message of the form `@name` or `@name {json}` is a call
///   to the tool `name` with that JSON input (`{}` when absent), numbered from 0 as `echo_0`,
///   `echo_1`, ...; the step stops with [`StopReason::ToolUse`]. Other lines are ignored. A
///   name the agent lacks, or input that is not JSON, ends the turn with the error a real model's
///   mistake would.
/// - **Results.** When the last user message holds tool results, their outputs come back as
///   text, one per line, and the step ends the turn.
///
/// For tests, offline use and `--model echo`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Echo;

impl Provider for Echo {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        let content = request
            .conversation
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map_or(&[][..], |m| &m.content[..]);
        let mut items = VecDeque::new();
        let mut reason = StopReason::EndTurn;
        if content.iter().any(|c| matches!(c, Content::ToolResult(_))) {
            let outputs = content.iter().filter_map(|c| match c {
                Content::ToolResult(result) => Some(result.output.as_str()),
                _ => None,
            });
            let text = outputs.collect::<Vec<_>>().join(
                "
",
            );
            items.push_back(Ok(Delta::Text(Text::from(text))));
        } else {
            let text = joined_text(content);
            let calls = tool_lines(&text);
            if calls.is_empty() {
                if !text.is_empty() {
                    items.push_back(Ok(Delta::Text(text)));
                }
            } else {
                reason = StopReason::ToolUse;
                for (index, (name, input)) in (0..).zip(calls) {
                    items.push_back(Ok(Delta::ToolCallStart {
                        index,
                        id: CallId::new(format!("echo_{index}")),
                        name: Text::from(String::from(name)),
                    }));
                    items.push_back(Ok(Delta::ToolCallInput {
                        index,
                        fragment: Text::from(String::from(input)),
                    }));
                }
            }
        }
        items.push_back(Ok(Delta::Stop {
            reason,
            usage: Usage::default(),
        }));
        Box::pin(Queue(items))
    }
}

/// The text parts of a message; a shared clone when it is a single block.
fn joined_text(content: &[Content]) -> Text {
    let mut parts = content.iter().filter_map(|c| match c {
        Content::Text(t) => Some(t),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return Text::default();
    };
    let Some(second) = parts.next() else {
        return first.clone();
    };
    let mut joined = String::from(first.as_str());
    joined.push_str(second);
    for part in parts {
        joined.push_str(part);
    }
    Text::from(joined)
}

/// The `@name {json}` lines of `text`, as (name, input) pairs.
fn tool_lines(text: &str) -> Vec<(&str, &str)> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix('@'))
        .map(|call| match call.split_once(char::is_whitespace) {
            Some((name, input)) => (name, input.trim()),
            None => (call, ""),
        })
        .collect()
}

/// A stream over items that are already available.
pub(crate) struct Queue<T>(pub(crate) VecDeque<T>);

impl<T> Unpin for Queue<T> {}

impl<T> Stream for Queue<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<T>> {
        Poll::Ready(self.0.pop_front())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.0.len(), Some(self.0.len()))
    }
}
