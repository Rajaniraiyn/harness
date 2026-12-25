//! Requests over a `WebSocket`, as `OpenAI`'s Responses API has it: a
//! message that asks, then the events of the reply, a message each. While the
//! connection is open its server remembers the last reply and all before it,
//! so that the next request needs only what is new.
//!
//! What it remembers is not kept track of here. A request says itself what
//! has to be known for its new part to be enough
//! ([`Request::follows`]): the whole text of the request before, and the id
//! of the reply to that. Whoever has the connection compares.

use alloc::string::String;

use crate::openai;
use crate::provider::Request;

/// Where the last reply is in a request's body, if its server remembers it
/// just as it is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Follows {
    /// The reply's id.
    pub(crate) id: String,
    /// Where the conversation begins,
    pub(crate) input: usize,
    /// and the reply,
    pub(crate) from: usize,
    /// and what follows it.
    pub(crate) to: usize,
}

/// What a message means for the connection it came over.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "hosts act on all of it")]
pub enum Heard {
    /// The reply goes on.
    More,
    /// That was all of it, and it is remembered by this id.
    Reply(String),
    /// Nothing more comes, and nothing is remembered.
    End,
    /// The connection is too old, or has forgotten: nothing was done. Another
    /// one takes the [whole](Request::whole) request.
    Stale,
}

/// See [`Heard`].
pub fn heard(message: &str) -> Heard {
    openai::heard(message)
}

/// How a body with a socket begins ([`Request::socket`]),
pub(crate) const HTTP: &str = r#"{"stream":true,"#;
/// what a message has instead,
const MESSAGE: &str = r#"{"type":"response.create","#;
/// and how both end.
const END: &str = "]}";

impl Request {
    /// All it says, but for how it ends: what the server remembers of it.
    pub fn says(&self) -> &str {
        let body = self.body.as_deref().unwrap_or_default();
        body.strip_suffix(END).unwrap_or(body)
    }

    /// The last reply's id, and what the request [said](Self::says) that it
    /// answered. A server that remembers just these needs only the
    /// [rest](Self::rest). `None`: send the [whole](Self::whole).
    pub fn follows(&self) -> Option<(&str, &str)> {
        let last = self.socket.as_ref()?.as_ref()?;
        Some((&last.id, self.body.as_ref()?.get(..last.from)?))
    }

    /// The message that has only what is new after the last reply.
    pub fn rest(&self) -> Option<String> {
        let last = self.socket.as_ref()?.as_ref()?;
        let body = self.body.as_ref()?;
        let how = body.get(HTTP.len()..last.input)?;
        let new = body.get(last.to..)?;
        let id = json::encode(&*last.id);
        Some(
            [
                MESSAGE,
                r#""previous_response_id":"#,
                &id,
                ",",
                how,
                new.strip_prefix(',').unwrap_or(new),
            ]
            .concat(),
        )
    }

    /// The message that has all of it. (The body is gone then.)
    pub fn whole(&mut self) -> String {
        let mut body = self.body.take().unwrap_or_default();
        if body.starts_with(HTTP) {
            body.replace_range(..HTTP.len(), MESSAGE);
        }
        body
    }
}
