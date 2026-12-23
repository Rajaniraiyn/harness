//! The [`agent::Host`] of the hub: requests go to `net`, calls to the tools,
//! waits to `rt`.

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Agent, Host, Response, Running, Tool};
use llm::{Call, Error, Request, ToolResult};

use crate::sub;

/// The network and the tools, as an agent sees them.
pub(crate) struct World {
    pub(crate) client: net::Client,
    pub(crate) tools: Vec<Box<dyn Tool>>,
    /// What a subagent has; it has none of its own.
    pub(crate) subs: Option<sub::Tools>,
    /// What those took in this turn.
    pub(crate) spent: Arc<Mutex<proto::Usage>>,
    /// When the last request went out that the provider still has in its
    /// cache.
    pub(crate) sent: Option<rt::Instant>,
    /// When the last one of a turn did.
    pub(crate) asked: Option<rt::Instant>,
}

impl World {
    pub(crate) fn tool(&self, name: &str) -> Option<&dyn Tool> {
        let tool = self.tools.iter().find(|t| t.spec().name == name);
        tool.map(|t| &**t)
    }
}

pub(crate) struct Bytes(net::BodyStream);

impl agent::Body for Bytes {
    type Chunk = bytes::Bytes;

    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<bytes::Bytes, Error>>> {
        self.0
            .poll_chunk(cx)
            .map(|chunk| chunk.map(|c| c.map_err(failed)))
    }
}

impl Host for World {
    type Sending = os::BoxFuture<'static, Result<Response<Bytes>, Error>>;
    type Body = Bytes;
    type Tool = Box<dyn Running + Send>;
    type Sleep = rt::Sleep;

    fn send(&mut self, request: Request) -> Self::Sending {
        self.asked = Some(rt::now());
        self.sent = self.asked;
        let client = self.client.clone();
        Box::pin(async move {
            let response = send(&client, request).await?;
            Ok(Response {
                status: response.status.as_u16(),
                retry_after: response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.to_str())
                    .map(str::to_owned),
                body: Bytes(response.body),
            })
        })
    }

    fn call(&mut self, call: Call<'_>, parent: &Agent) -> Self::Tool {
        if call.name == sub::NAME {
            let Some(tools) = &self.subs else {
                return Box::new(agent::Ready::new(ToolResult::error(sub::NONE)));
            };
            return sub::start(call.input, parent, &self.client, tools, &self.spent);
        }
        match self.tool(call.name) {
            Some(tool) => tool.start(call.input),
            None => Box::new(agent::Ready::new(ToolResult::error("no such tool"))),
        }
    }

    fn sleep(&mut self, time: Duration) -> rt::Sleep {
        rt::sleep(time)
    }
}

pub(crate) async fn send(client: &net::Client, request: Request) -> Result<net::Response, Error> {
    let mut to = match request.body {
        Some(body) => net::Request::post(request.url).body(body.into_bytes()),
        None => net::Request::get(request.url),
    };
    for (name, value) in &request.headers {
        // Some of them are keys, and only the protocol knows which.
        to = to.secret_header(name, value).map_err(failed)?;
    }
    client.send(to).await.map_err(failed)
}

#[expect(clippy::needless_pass_by_value, reason = "it is what `map_err` passes")]
pub(crate) fn failed(e: net::NetError) -> Error {
    use net::NetError::{Invalid, Tls, Unsupported};
    Error {
        transient: !matches!(e, Invalid(_) | Tls(_) | Unsupported(_)),
        ..Error::network(e.to_string())
    }
}
