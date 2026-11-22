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

/// Echoes the text of the last user message as one [`Delta::Text`], then stops with
/// [`StopReason::EndTurn`]. For tests, offline use and `--model echo`; it never calls tools.
#[derive(Clone, Copy, Debug, Default)]
pub struct Echo;

impl Provider for Echo {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        let mut items = VecDeque::with_capacity(2);
        let text = last_user_text(&request);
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

/// The text of the last user message; a shared clone when it is a single block.
fn last_user_text(request: &ModelRequest<'_>) -> Text {
    let Some(message) = request
        .conversation
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
    else {
        return Text::default();
    };
    let mut parts = message.content.iter().filter_map(|c| match c {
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
