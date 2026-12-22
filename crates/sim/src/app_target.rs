//! Wiring `app::run` into the world.

use std::sync::Arc;

use crate::world::ENDPOINT;

/// Run the app with the world's capabilities: an OpenAI-compatible
/// endpoint served by the world, `TERM=xterm-256color`, a state directory
/// for the history file.
///
/// # Errors
/// The app's I/O error.
pub(crate) async fn run(
    term: Box<dyn os::Terminal>,
    fs: Arc<dyn os::Fs>,
    client: net::Client,
    cwd: &str,
) -> std::io::Result<i32> {
    let caps = app::Caps {
        term,
        fs,
        env: os::Env {
            cwd: cwd.into(),
            term: Some("xterm-256color".into()),
            state_dir: Some("/home/sim/.local/state/harness".into()),
            no_color: None,
        },
        net: client,
    };
    let config = app::Config {
        agent: app::AgentConfig::Endpoint {
            url: ENDPOINT.into(),
            model: "sim-model".into(),
            api_key: Some("sk-sim".into()),
        },
        first_message: None,
        history_file: true,
    };
    app::run(caps, config).await
}
