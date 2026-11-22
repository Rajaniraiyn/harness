//! The `OpenAI` chat-completions provider (also compatible local servers).

use std::fmt;

use net::{Client, Url};

use crate::agent::{BoxStream, Credentials, Delta, Error, ModelRequest, Provider, Text};

/// Streams model steps from a chat-completions endpoint, including streamed `tool_calls`.
///
/// Works with `OpenAI` and with compatible local servers. The key, if any, is looked up through
/// the [`Credentials`] right before each request.
#[expect(
    dead_code,
    reason = "U15 sends requests with the client and credentials"
)]
pub struct OpenAi {
    client: Client,
    base: Url,
    credentials: Option<Credentials>,
    model: Text,
}

impl OpenAi {
    /// The conventional environment variable holding the API key.
    pub const ENV_VAR: &'static str = "OPENAI_API_KEY";

    /// A provider for `model` at `base`, sending through `client`.
    ///
    /// `credentials` of `None` sends no key, for a keyless local server.
    #[must_use]
    pub fn new(client: Client, base: Url, credentials: Option<Credentials>, model: &str) -> Self {
        Self {
            client,
            base,
            credentials,
            model: Text::from(model.to_owned()),
        }
    }
}

impl fmt::Debug for OpenAi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAi")
            .field("base", &self.base)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Provider for OpenAi {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        todo!("U15: chat-completions request, SSE decode into deltas")
    }
}
