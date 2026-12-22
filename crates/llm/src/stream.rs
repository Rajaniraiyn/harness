use alloc::borrow::ToOwned as _;
use alloc::vec::Vec;

use crate::message::{Block, Reply, Stop, Usage};
use crate::price::{self, Price};
use crate::provider::{Error, Protocol};
use sse::{Sse, TooLong};

/// What just arrived. The [`Reply`] keeps it all; these are for showing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delta<'a> {
    /// More prose.
    Text(&'a str),
    /// More reasoning; empty where it begins.
    Thinking(&'a str),
    /// A tool call begins.
    Call {
        /// Which tool.
        name: &'a str,
    },
}

/// Shows a [`Delta`].
pub(crate) type Show<'s> = &'s mut dyn FnMut(Delta<'_>);

/// A reply under construction: what a [`Protocol`] writes into.
#[derive(Clone, Debug, Default)]
pub struct Draft {
    reply: Reply,
    /// The provider's number for each block, and where it is.
    slots: Vec<(u64, usize)>,
    done: bool,
}

impl Draft {
    /// The server's names for the reply and the model.
    pub fn begin(&mut self, id: &str, model: &str) {
        id.clone_into(&mut self.reply.id);
        model.clone_into(&mut self.reply.model);
    }

    /// Add `block`, which the provider calls `slot`.
    pub fn block(&mut self, slot: u64, block: Block, show: Show<'_>) {
        match &block {
            Block::Text { text, .. } if !text.is_empty() => show(Delta::Text(text)),
            // Told even without text: there may never be any.
            Block::Thinking { text, .. } => show(Delta::Thinking(text)),
            Block::ToolCall { name, .. } => show(Delta::Call { name }),
            _ => {}
        }
        self.slots.push((slot, self.reply.content.len()));
        self.reply.content.push(block);
    }

    /// The block with that number.
    ///
    /// # Errors
    /// No such block has begun.
    pub fn slot(&mut self, slot: u64) -> Result<&mut Block, Error> {
        let at = self.slots.iter().rev().find(|s| s.0 == slot);
        at.and_then(|&(_, at)| self.reply.content.get_mut(at))
            .ok_or_else(|| Error::protocol("the server sent events out of order"))
    }

    /// More of the text, reasoning or tool input in `slot`.
    ///
    /// # Errors
    /// No such block has begun.
    pub fn grow(&mut self, slot: u64, more: &str, show: Show<'_>) -> Result<(), Error> {
        match self.slot(slot)? {
            Block::Text { text, .. } => {
                text.push_str(more);
                show(Delta::Text(more));
            }
            Block::Thinking { text, .. } => {
                text.push_str(more);
                show(Delta::Thinking(more));
            }
            Block::ToolCall { input, .. } => input.push_str(more),
            Block::Raw { .. } => {}
        }
        Ok(())
    }

    /// The reply so far.
    pub fn reply(&self) -> &Reply {
        &self.reply
    }

    /// The token counts, to update.
    pub fn usage(&mut self) -> &mut Usage {
        &mut self.reply.usage
    }

    /// Why the model stopped.
    pub fn stop(&mut self, stop: Stop) {
        self.reply.stop = stop;
    }

    /// Nothing more will come.
    pub fn done(&mut self) {
        self.done = true;
    }
}

/// Decodes one response body ([`Provider::stream`](crate::Provider::stream)).
#[derive(Debug)]
pub struct Stream {
    protocol: &'static dyn Protocol,
    sse: Sse,
    draft: Draft,
    /// What the models may cost there.
    prices: &'static [Price],
}

impl Stream {
    pub(crate) fn new(protocol: &'static dyn Protocol, base: &str) -> Self {
        let mut draft = Draft::default();
        draft.reply.protocol = protocol.name();
        base.clone_into(&mut draft.reply.server);
        Self {
            protocol,
            sse: Sse::default(),
            draft,
            // Other servers have prices of their own.
            prices: if base == protocol.home() {
                protocol.prices()
            } else {
                &[]
            },
        }
    }

    /// Feed body bytes, cut anywhere. `show` sees what they add.
    ///
    /// # Errors
    /// The server reported an error, or sent something unreadable. The reply
    /// so far stays available.
    pub fn push(&mut self, bytes: &[u8], show: &mut dyn FnMut(Delta<'_>)) -> Result<(), Error> {
        let Self {
            protocol,
            sse,
            draft,
            ..
        } = self;
        sse.push(bytes, |data| {
            let event = core::str::from_utf8(data)
                .map_err(|_| Error::protocol("the server sent an event that is not UTF-8"))?;
            accept(*protocol, draft, event, show)
        })
    }

    /// Take one event by itself: a `WebSocket` message, a line of a log. The
    /// transport did the framing.
    ///
    /// # Errors
    /// As [`push`](Self::push).
    pub fn event(&mut self, event: &str, show: &mut dyn FnMut(Delta<'_>)) -> Result<(), Error> {
        accept(self.protocol, &mut self.draft, event, show)
    }

    /// The reply is complete; later bytes are ignored.
    pub fn is_done(&self) -> bool {
        self.draft.done
    }

    /// The reply so far.
    pub fn reply(&self) -> &Reply {
        &self.draft.reply
    }

    /// The body is over.
    ///
    /// # Errors
    /// It ended before the model said why it stopped.
    pub fn end(&self) -> Result<(), Error> {
        if self.draft.reply.stop == Stop::Unfinished {
            return Err(Error::network(
                "the connection closed before the reply was complete".to_owned(),
            ));
        }
        Ok(())
    }

    /// The reply, as far as it got. One without an ending is
    /// [`Stop::Unfinished`].
    pub fn into_reply(self) -> Reply {
        let mut reply = self.draft.reply;
        // (Another model than the one asked may have answered.)
        let price = price::find(self.prices, &reply.model);
        reply.usage.cost = price.map(|p| p.of(reply.usage));
        reply
    }
}

fn accept(
    protocol: &dyn Protocol,
    draft: &mut Draft,
    event: &str,
    show: Show<'_>,
) -> Result<(), Error> {
    if draft.done || event.is_empty() || event == "[DONE]" {
        return Ok(());
    }
    protocol.event(event, draft, show)
}

impl From<TooLong> for Error {
    fn from(e: TooLong) -> Self {
        Self::protocol(&alloc::format!("{e}"))
    }
}

impl From<json::Error> for Error {
    fn from(e: json::Error) -> Self {
        Self::protocol(&alloc::format!("the server's answer is unreadable: {e}"))
    }
}
