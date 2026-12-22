//! What both encoders need.

use alloc::borrow::Cow;

use json::{Encode, Writer};

use crate::message::{Block, Call, Message, Part, Reply, ToolResult};

/// A block to send, a tool call with the id it goes by.
pub(crate) enum Item<'a> {
    Block(&'a Block),
    Call {
        id: Cow<'a, str>,
        call: Call<'a>,
        native: &'a str,
    },
}

/// A conversation entry with something to send.
pub(crate) enum Turn<'a> {
    User(&'a [Part]),
    Assistant(&'a Reply, usize),
    /// Results, and the reply (with its place) whose calls they answer.
    Tools(&'a [ToolResult], &'a Reply, usize),
}

/// The conversation for `protocol`, without entries that would be empty.
pub(crate) fn turns<'a>(
    messages: &'a [Message],
    protocol: &'static str,
) -> impl Iterator<Item = Turn<'a>> {
    messages
        .iter()
        .enumerate()
        .filter_map(move |(at, m)| match m {
            Message::User(parts) => parts.iter().any(sent).then_some(Turn::User(parts)),
            Message::Assistant(reply) => {
                let any = reply.replay(protocol).next().is_some();
                any.then_some(Turn::Assistant(reply, at))
            }
            Message::Tools(results) => match messages[..at].last() {
                Some(Message::Assistant(reply)) if reply.calls().next().is_some() => {
                    Some(Turn::Tools(results, reply, at - 1))
                }
                _ => None,
            },
        })
}

/// Blank text is not sent: providers refuse it.
pub(crate) fn sent(part: &Part) -> bool {
    !matches!(part, Part::Text(t) if t.trim().is_empty())
}

/// What to send of the reply at `at`.
pub(crate) fn items<'a>(
    reply: &'a Reply,
    at: usize,
    protocol: &'static str,
) -> impl Iterator<Item = Item<'a>> {
    let mut nth = 0;
    reply.replay(protocol).map(move |b| {
        let Block::ToolCall {
            id,
            name,
            input,
            native,
        } = b
        else {
            return Item::Block(b);
        };
        nth += 1;
        let own = reply.protocol == protocol;
        Item::Call {
            id: call_id(own, id, at, nth),
            call: Call { name, input },
            native: if own { native } else { "" },
        }
    })
}

/// The results answering the reply at `at`, each with its call's id.
pub(crate) fn answers<'a>(
    results: &'a [ToolResult],
    reply: &'a Reply,
    at: usize,
    protocol: &'static str,
) -> impl Iterator<Item = (Cow<'a, str>, &'a ToolResult)> {
    let ids = items(reply, at, protocol).filter_map(|i| match i {
        Item::Call { id, .. } => Some(id),
        Item::Block(_) => None,
    });
    ids.zip(results)
}

/// The id a call goes by: the provider's own, or its place in the log where
/// another provider made it (each has its own idea of a valid id).
fn call_id(own: bool, id: &str, message: usize, nth: usize) -> Cow<'_, str> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    if own && !id.is_empty() && id.bytes().all(valid) {
        Cow::Borrowed(id)
    } else {
        Cow::Owned(alloc::format!("call_{message}_{nth}"))
    }
}

/// The input's JSON. Providers only take objects: anything else goes back
/// wrapped, so the model sees what it wrote.
pub(crate) fn input(call: Call<'_>) -> Cow<'_, str> {
    #[derive(Encode)]
    struct Invalid<'a> {
        #[json(name = "INVALID_JSON")]
        text: &'a str,
    }
    match call.object() {
        Some(object) => Cow::Borrowed(object),
        None => Cow::Owned(json::encode(&Invalid { text: call.input })),
    }
}

/// Writes `items` as an array.
pub(crate) fn list<T: Encode>(w: &mut Writer, items: impl Iterator<Item = T>) {
    w.comma();
    w.lit("[");
    for item in items {
        item.encode(w);
    }
    w.lit("]");
}

/// Room for the body: the text, some escapes, some structure.
pub(crate) fn capacity(messages: &[Message]) -> usize {
    let part = |p: &Part| match p {
        Part::Text(t) => t.len(),
        Part::Image(crate::Image::Bytes { data, .. }) => data.len() / 3 * 4,
        Part::Image(crate::Image::Url(url)) => url.len(),
    };
    let block = |b: &Block| match b {
        Block::Text { text, native } | Block::Thinking { text, native } => {
            text.len() + native.len()
        }
        Block::ToolCall { input, .. } => input.len(),
        Block::Raw { json, .. } => json.len(),
    };
    let text: usize = messages
        .iter()
        .map(|m| match m {
            Message::User(parts) => parts.iter().map(part).sum::<usize>(),
            Message::Assistant(r) => r.content.iter().map(block).sum(),
            Message::Tools(r) => r.iter().flat_map(|r| &r.content).map(part).sum(),
        })
        .sum();
    text + text / 16 + messages.len() * 128 + 2048
}
