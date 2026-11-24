//! The provider seam: a model request in, a stream of deltas out.

use std::num::NonZeroU32;

use crate::agent::{BoxStream, CallId, Conversation, Error, StopReason, Text, ToolSpec, Usage};

/// What one model step streams.
///
/// `index` ties together the fragments of one tool call, so parallel calls may interleave.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Delta {
    /// A fragment of the answer text.
    Text(Text),
    /// A fragment of the model's reasoning text.
    Thinking(Text),
    /// The signature that authenticates the preceding thinking.
    ThinkingSignature(Text),
    /// An opaque block of withheld reasoning, complete in this one delta.
    RedactedThinking(Text),
    /// A tool call begins: its position in this step, its id and the tool's name.
    ToolCallStart {
        /// Position of the call within the step.
        index: u32,
        /// Provider-assigned id of the call; unique within the step.
        id: CallId,
        /// Name of the tool being called.
        name: Text,
    },
    /// A fragment of the JSON input of the call at `index`.
    ToolCallInput {
        /// Position of the call within the step.
        index: u32,
        /// The next piece of the input text; the pieces concatenate to one JSON value.
        fragment: Text,
    },
    /// The step is over. Always the last delta of a well-formed stream.
    Stop {
        /// Why the model stopped.
        reason: StopReason,
        /// Tokens used by this step.
        usage: Usage,
    },
}

/// One model request: the history, the tools on offer and the output limit.
///
/// It only borrows for the synchronous call to [`Provider::stream`]; the stream it returns
/// owns everything it needs.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ModelRequest<'a> {
    /// The history to continue, including the pending input.
    pub conversation: &'a Conversation,
    /// The tools the model may call; empty for none.
    pub tools: &'a [ToolSpec],
    /// Upper bound on the tokens the model may generate.
    pub max_tokens: NonZeroU32,
}

impl<'a> ModelRequest<'a> {
    /// A request to continue `conversation` with `tools` on offer, generating at most
    /// `max_tokens` tokens.
    #[must_use]
    pub fn new(
        conversation: &'a Conversation,
        tools: &'a [ToolSpec],
        max_tokens: NonZeroU32,
    ) -> Self {
        Self {
            conversation,
            tools,
            max_tokens,
        }
    }
}

/// Maps a [`ModelRequest`] to a stream of [`Delta`]s: any LLM, local or remote, HTTP or not.
///
/// The returned stream owns everything it needs (`'static`). It is built synchronously (the
/// request body is serialized up front) and performs I/O only when polled. Dropping it cancels
/// the request. A well-formed stream ends with one [`Delta::Stop`]; the turn treats a stream
/// that ends without one as an error.
pub trait Provider: Send + Sync {
    /// Starts one model step for `request`.
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>>;
}
