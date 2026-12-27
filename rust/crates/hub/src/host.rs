//! The [`agent::Host`] of the hub: requests go to `net`, calls to the tools,
//! waits to `rt`.

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use agent::{Agent, Host, Response, Running, Tool};
use llm::{Call, Error, Request, ToolResult};

use crate::line::{self, Line};

/// The network and the tools, as an agent sees them.
pub(crate) struct World {
    pub(crate) client: net::Client,
    pub(crate) tools: Vec<Box<dyn Tool>>,
    /// What subagents took in this turn.
    pub(crate) spent: Arc<Mutex<proto::Usage>>,
    /// When the last request went out that the provider still has in its
    /// cache.
    pub(crate) sent: Option<rt::Instant>,
    /// When the last one of a turn did.
    pub(crate) asked: Option<rt::Instant>,
    /// To a server that remembers what it last said.
    pub(crate) line: Arc<Mutex<Line>>,
}

impl World {
    pub(crate) fn tool(&self, name: &str) -> Option<&dyn Tool> {
        let tool = self.tools.iter().find(|t| t.spec().name == name);
        tool.map(|t| &**t)
    }

    /// No call is on its way any more.
    pub(crate) fn settle(&self) {
        self.tools.iter().for_each(|t| t.settle());
    }
}

/// A response's body.
pub(crate) enum Bytes {
    Http(net::BodyStream),
    Line(line::Reply),
}

impl agent::Body for Bytes {
    type Chunk = bytes::Bytes;

    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<bytes::Bytes, Error>>> {
        match self {
            Self::Http(body) => body
                .poll_chunk(cx)
                .map(|chunk| chunk.map(|c| c.map_err(failed))),
            Self::Line(reply) => reply.poll_chunk(cx),
        }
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
        let (client, line) = (self.client.clone(), Arc::clone(&self.line));
        Box::pin(async move {
            let mut request = request;
            if let Some(reply) = line::ask(&client, &mut request, &line).await? {
                return Ok(Response {
                    status: 200,
                    retry_after: None,
                    body: Bytes::Line(reply),
                });
            }
            let refused = request.socket.is_some();
            let response = send(&client, request).await?;
            // Where only this gets through, only this is used.
            if refused && response.status.is_success() {
                line::lock(&line).none = true;
            }
            Ok(Response {
                status: response.status.as_u16(),
                retry_after: response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.to_str())
                    .map(str::to_owned),
                body: Bytes::Http(response.body),
            })
        })
    }

    fn call(&mut self, call: Call<'_>, parent: &Agent) -> Self::Tool {
        match self.tool(call.name) {
            Some(tool) => tool.start(call.input, parent),
            None => Box::new(agent::Ready::new(ToolResult::error("no such tool"))),
        }
    }

    fn sleep(&mut self, time: Duration) -> rt::Sleep {
        rt::sleep(time)
    }
}

/// The least worth compressing, in bytes: the first packets of a connection
/// take as much at once.
const PACK: usize = 16 << 10;

/// Send it, compressed if it is long and the server is known to take that:
/// all of a conversation goes out with every request, and uploads are slow.
async fn send(client: &net::Client, mut request: Request) -> Result<net::Response, Error> {
    let body = request
        .body
        .take()
        .map(|b| bytes::Bytes::from(b.into_bytes()));
    if let Some(body) = body.clone().filter(|b| b.len() >= PACK)
        && !request.packs.is_empty()
        && let Some(packed) = {
            let packs = request.packs;
            rt::spawn_blocking(move || net::pack(&body, packs)).await
        }
    {
        let response = post(client, &request, Some(packed.into()), request.packs).await?;
        // Something on the way may not know what to do with it.
        if !matches!(response.status.as_u16(), 400 | 415) {
            return Ok(response);
        }
    }
    post(client, &request, body, "").await
}

/// Send it, and get all of a short answer.
pub(crate) async fn fetch(
    client: &net::Client,
    request: Request,
    max: u64,
) -> Result<bytes::Bytes, Error> {
    let response = send(client, request).await?;
    let status = response.status;
    let body = response.bytes_limited(max).await.map_err(failed)?;
    if status.is_success() {
        Ok(body)
    } else {
        Err(Error::status(status.as_u16(), None, &body))
    }
}

async fn post(
    client: &net::Client,
    request: &Request,
    body: Option<bytes::Bytes>,
    encoding: &str,
) -> Result<net::Response, Error> {
    let mut to = match body {
        Some(body) => net::Request::post(&*request.url).body(body),
        None => net::Request::get(&*request.url),
    };
    if !encoding.is_empty() {
        to = to.header("content-encoding", encoding).map_err(failed)?;
    }
    client.send(headed(to, request)?).await.map_err(failed)
}

/// `to` with the headers of `request`.
pub(crate) fn headed(mut to: net::Request, request: &Request) -> Result<net::Request, Error> {
    for (name, value) in &request.headers {
        // Some of them are keys, and only the protocol knows which.
        to = to.secret_header(name, value).map_err(failed)?;
    }
    Ok(to)
}

#[expect(clippy::needless_pass_by_value, reason = "it is what `map_err` passes")]
pub(crate) fn failed(e: net::NetError) -> Error {
    use net::NetError::{Invalid, Tls, Unsupported};
    Error {
        transient: !matches!(e, Invalid(_) | Tls(_) | Unsupported(_)),
        ..Error::network(e.to_string())
    }
}
