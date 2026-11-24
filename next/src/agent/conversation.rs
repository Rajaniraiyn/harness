//! Conversation values: messages, tool calls and results, usage.
//!
//! With the `serde` feature the conversation and its parts are serde types (`Text` as a
//! string, `Bytes` as bytes, `RawJson` as its text; see `wire`).

use net::{Bytes, Text};

use crate::agent::RawJson;

/// The id a model gives a tool call; the result echoes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CallId(#[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))] Text);

impl CallId {
    /// Wraps a provider-assigned id.
    #[must_use]
    pub fn new(id: impl Into<Text>) -> Self {
        Self(id.into())
    }

    /// The id text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who a message is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum Role {
    /// The human (and tool results).
    User,
    /// The model.
    Assistant,
}

/// One piece of a message.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum Content {
    /// Plain text.
    Text(#[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))] Text),
    /// Model reasoning, with its provider signature when one was given.
    Thinking {
        /// The reasoning text.
        #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))]
        text: Text,
        /// The provider's signature over it.
        #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::opt_text"))]
        signature: Option<Text>,
    },
    /// Reasoning the provider withheld, as the opaque block it must get back unchanged.
    RedactedThinking(#[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))] Text),
    /// A tool the model wants run.
    ToolCall(ToolCall),
    /// The outcome of a tool call.
    ToolResult(ToolResult),
    /// An attached file.
    File {
        /// Where it came from.
        path: Box<str>,
        /// Its contents.
        #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::bytes"))]
        bytes: Bytes,
        /// Its media type.
        #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))]
        media: Text,
    },
}

/// A turn of the conversation: a role and its content in order.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Message {
    /// Who sent it.
    pub role: Role,
    /// What it holds, in order.
    pub content: Vec<Content>,
}

impl Message {
    /// A user message of one text part.
    #[must_use]
    pub fn user(text: impl Into<Text>) -> Self {
        Self {
            role: Role::User,
            content: vec![Content::Text(text.into())],
        }
    }

    /// An assistant message of one text part.
    #[must_use]
    pub fn assistant(text: impl Into<Text>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![Content::Text(text.into())],
        }
    }

    /// The text parts, in order; other content is skipped.
    pub fn text(&self) -> impl Iterator<Item = &str> {
        self.content.iter().filter_map(|c| match c {
            Content::Text(t) => Some(t.as_str()),
            _ => None,
        })
    }
}

/// A request from the model to run a tool.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ToolCall {
    /// The call's id.
    pub id: CallId,
    /// The tool's name.
    #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))]
    pub name: Text,
    /// The validated JSON input.
    pub input: RawJson,
}

/// The outcome of one tool call.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ToolResult {
    /// The id of the call this answers.
    pub id: CallId,
    /// What the tool produced.
    #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))]
    pub output: Text,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Whether the output was cut to fit the cap.
    pub truncated: bool,
}

/// A plain value the embedder stores: the system prompt and the messages so far.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Conversation {
    /// The system prompt.
    #[cfg_attr(feature = "serde", serde(with = "crate::agent::wire::text"))]
    pub system: Text,
    /// The messages, oldest first.
    pub messages: Vec<Message>,
}

impl Conversation {
    /// An empty conversation with the given system prompt.
    #[must_use]
    pub fn new(system: impl Into<Text>) -> Self {
        Self {
            system: system.into(),
            messages: Vec::new(),
        }
    }
}

impl Extend<Message> for Conversation {
    fn extend<I: IntoIterator<Item = Message>>(&mut self, iter: I) {
        self.messages.extend(iter);
    }
}

impl FromIterator<Message> for Conversation {
    fn from_iter<I: IntoIterator<Item = Message>>(iter: I) -> Self {
        Self {
            system: Text::default(),
            messages: iter.into_iter().collect(),
        }
    }
}

/// What the model is told about a tool.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    /// The tool's name.
    pub name: Text,
    /// What it does, for the model.
    pub description: Text,
    /// The JSON Schema of its input.
    pub schema: RawJson,
    /// Whether each call needs the user's approval first.
    pub needs_approval: bool,
}

/// Token counts for one model step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens.
    pub input: u32,
    /// Output tokens.
    pub output: u32,
    /// Input tokens served from the prompt cache.
    pub cache_read: u32,
    /// Input tokens written to the prompt cache.
    pub cache_write: u32,
}

/// Why a model step stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The model finished.
    EndTurn,
    /// The model wants tools run.
    ToolUse,
    /// The token limit was reached.
    MaxTokens,
    /// The model declined.
    Refusal,
    /// A provider-specific reason.
    Other(Text),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_text_skips_other_content() {
        let mut m = Message::assistant("a");
        m.content.push(Content::Thinking {
            text: Text::from_static("t"),
            signature: None,
        });
        m.content.push(Content::Text(Text::from_static("b")));
        assert_eq!(m.role, Role::Assistant);
        assert_eq!(m.text().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(Message::user(String::from("x")).role, Role::User);
    }

    #[test]
    fn conversation_collects_and_extends() {
        let mut c: Conversation = [Message::user("hi")].into_iter().collect();
        assert_eq!(c.system.as_str(), "");
        c.extend([Message::assistant("yo")]);
        assert_eq!(c.messages.len(), 2);
        assert_eq!(Conversation::new("sys").system.as_str(), "sys");
    }

    #[test]
    fn call_id_roundtrips() {
        assert_eq!(CallId::new("toolu_1").as_str(), "toolu_1");
        assert_eq!(CallId::new("a"), CallId::new(String::from("a")));
    }
}
