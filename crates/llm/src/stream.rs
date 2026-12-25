use alloc::borrow::{Cow, ToOwned as _};
use alloc::string::String;
use alloc::vec::Vec;

use crate::message::{Block, Reply, Stop, Usage};
use crate::price;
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
    /// The slot that grew last, and with which text: where that lies and how
    /// long it is.
    grew: Option<(u64, usize, usize)>,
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
        self.grew = Some((slot, more.as_ptr().addr(), more.len()));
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
    last: Last,
}

/// The last event that made a block grow by a string in it. Nearly all events
/// of a reply differ from the one before in that string alone, and so does
/// what they mean: comparing is far less work than reading them. (This holds
/// as no protocol has an event that makes two blocks grow.)
#[derive(Debug, Default)]
struct Last {
    slot: u64,
    before: String,
    /// Empty: there was none.
    after: String,
}

impl Last {
    /// The string in `event`, if all else is the same.
    fn more<'a>(&self, event: &'a str) -> Option<Cow<'a, str>> {
        let mut rest = json::Reader::new(event.strip_prefix(&*self.before)?);
        let more = rest.string().ok()?;
        (!self.after.is_empty() && rest.rest() == self.after).then_some(more)
    }

    /// `event` was read, and made `draft` grow. (One with an escape in its
    /// string is not remembered: the text is not a part of it.)
    fn learn(&mut self, event: &str, draft: &mut Draft) {
        if let Some((slot, at, len)) = draft.grew.take()
            && let Some(start) = at.checked_sub(event.as_ptr().addr())
            && let Some(before) = start.checked_sub(1).and_then(|quote| event.get(..quote))
            && let Some(after) = event.get(start + len + 1..)
        {
            self.slot = slot;
            before.clone_into(&mut self.before);
            after.clone_into(&mut self.after);
        }
    }
}

impl Stream {
    pub(crate) fn new(protocol: &'static dyn Protocol, base: &str) -> Self {
        let mut draft = Draft::default();
        draft.reply.protocol = protocol.about().name;
        base.clone_into(&mut draft.reply.server);
        Self {
            protocol,
            sse: Sse::default(),
            draft,
            last: Last::default(),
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
            last,
        } = self;
        sse.push(bytes, |data| {
            let event = core::str::from_utf8(data)
                .map_err(|_| Error::protocol("the server sent an event that is not UTF-8"))?;
            accept(*protocol, draft, last, event, show)
        })
    }

    /// Take one event by itself: a `WebSocket` message, a line of a log. The
    /// transport did the framing.
    ///
    /// # Errors
    /// As [`push`](Self::push).
    pub fn event(&mut self, event: &str, show: &mut dyn FnMut(Delta<'_>)) -> Result<(), Error> {
        accept(self.protocol, &mut self.draft, &mut self.last, event, show)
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
        // (It is kept, and grew by doubling.)
        for block in &mut reply.content {
            if let Block::Text { text, .. }
            | Block::Thinking { text, .. }
            | Block::ToolCall { input: text, .. } = block
            {
                text.shrink_to_fit();
            }
        }
        // (Another model than the one asked may have answered.)
        reply.usage.cost = price::cost(&reply.server, &reply.model, reply.usage);
        reply
    }
}

fn accept(
    protocol: &dyn Protocol,
    draft: &mut Draft,
    last: &mut Last,
    event: &str,
    show: Show<'_>,
) -> Result<(), Error> {
    if draft.done || event.is_empty() || event == "[DONE]" {
        return Ok(());
    }
    if let Some(more) = last.more(event) {
        return draft.grow(last.slot, &more, show);
    }
    draft.grew = None;
    protocol.event(event, draft, show)?;
    last.learn(event, draft);
    Ok(())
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
