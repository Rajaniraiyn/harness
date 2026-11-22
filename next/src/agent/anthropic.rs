//! The Anthropic Messages API provider.

use std::fmt;

use net::{Client, Url};

use crate::agent::{BoxStream, Credentials, Delta, Error, ModelRequest, Provider, Text};

/// Streams model steps from the Anthropic Messages API: SSE events, thinking with its
/// signature, tool use and prompt-cache usage.
///
/// The key is looked up through the [`Credentials`] right before each request.
#[expect(
    dead_code,
    reason = "U15 sends requests with the client and credentials"
)]
pub struct Anthropic {
    client: Client,
    credentials: Credentials,
    base: Url,
    model: Text,
}

impl Anthropic {
    /// The conventional environment variable holding the API key.
    pub const ENV_VAR: &'static str = "ANTHROPIC_API_KEY";

    /// The public API's base URL; the Messages endpoint is `{base}/messages`.
    pub const DEFAULT_BASE: &'static str = "https://api.anthropic.com/v1";

    /// A provider for `model` that sends through `client` to the API under `base` (the public
    /// [`Anthropic::DEFAULT_BASE`], or a gateway or proxy) with keys from `credentials`.
    #[must_use]
    pub fn new(client: Client, base: Url, credentials: Credentials, model: &str) -> Self {
        Self {
            client,
            credentials,
            base,
            model: Text::from(model.to_owned()),
        }
    }
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anthropic")
            .field("base", &self.base)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Provider for Anthropic {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        todo!("U15: Messages API request, SSE decode into deltas")
    }
}
