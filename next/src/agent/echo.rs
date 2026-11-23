//! An offline provider that echoes the last user message.

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::agent::{
    BoxStream, Content, Delta, Error, ModelRequest, Provider, Role, StopReason, Text, Usage,
};

/// Echoes the last user message as one [`Delta::Text`], then stops with
/// [`StopReason::EndTurn`], so a harness runs end to end with no network and no model.
///
/// Text only: the echo never calls a tool and never reads a message for commands. For tests,
/// offline use and `--model echo`.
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
        let text = joined_text(content);
        let mut items = VecDeque::new();
        if !text.is_empty() {
            items.push_back(Ok(Delta::Text(text)));
        }
        items.push_back(Ok(Delta::Stop {
            reason: StopReason::EndTurn,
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
