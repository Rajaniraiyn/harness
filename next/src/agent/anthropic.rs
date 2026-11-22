//! The Anthropic Messages API provider.

use std::fmt;

use net::{Client, Url};

use crate::agent::{BoxStream, Credentials, Delta, Error, ModelRequest, Provider, Text};

/// The messages endpoint; a static invariant, so parsing it cannot fail.
const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";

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
    endpoint: Url,
    model: Text,
}

impl Anthropic {
    /// The conventional environment variable holding the API key.
    pub const ENV_VAR: &'static str = "ANTHROPIC_API_KEY";

    /// A provider for `model` that sends through `client` with keys from `credentials`.
    ///
    /// # Panics
    ///
    /// Never in practice: it parses a static URL, which is a compile-time invariant.
    #[must_use]
    pub fn new(client: Client, credentials: Credentials, model: &str) -> Self {
        let endpoint = Url::try_from(ENDPOINT).expect("the static endpoint URL is valid");
        Self {
            client,
            credentials,
            endpoint,
            model: Text::from(model.to_owned()),
        }
    }
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anthropic")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Provider for Anthropic {
    fn stream(&self, request: ModelRequest<'_>) -> BoxStream<'static, Result<Delta, Error>> {
        todo!("U15: Messages API request, SSE decode into deltas")
    }
}
