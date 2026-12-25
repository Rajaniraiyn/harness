//! A server that has sockets too, for tests and simulations (feature
//! `testing`), made of one that has not.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use llm::testing::Memory;
use net::transport::{BoxFuture, ChunkSender, Prepared, Transport, WsTransport};
use net::{NetError, WsMessage};

/// What goes wrong with a socket (the rest is up to the server behind it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "tests name them")]
pub enum Trouble {
    /// The upgrade is refused.
    Refused,
    /// The last reply is forgotten.
    Forgets,
    /// The connection is open for too long.
    TooOld,
    /// The connection ends after so many messages of the reply.
    Ends(usize),
}

/// The server behind it finds this header with what came over a socket.
pub const SOCKET: &str = "x-socket";

/// What goes wrong with this message; without one, with a new connection.
pub type Troubles = Box<dyn Fn(Option<&str>) -> Option<Trouble> + Send + Sync>;

/// `server`, which answers on a socket what it would answer to the plain
/// request that has all of the conversation.
pub struct Sockets<T> {
    server: Arc<T>,
    shared: Arc<Shared>,
}

struct Shared {
    troubles: Troubles,
    heard: Mutex<Vec<String>>,
}

impl<T> std::fmt::Debug for Sockets<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sockets").finish_non_exhaustive()
    }
}

impl<T> Sockets<T> {
    /// See [`Sockets`].
    pub fn new(server: Arc<T>, troubles: Troubles) -> Self {
        let heard = Mutex::default();
        Self {
            server,
            shared: Arc::new(Shared { troubles, heard }),
        }
    }

    /// What arrived since the last time: each message, and `+` and `-` for a
    /// connection that began and ended.
    pub fn heard(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.heard())
    }
}

impl Shared {
    fn heard(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The plain way only.
struct Plain<T>(Arc<T>);

impl<T: Transport> Transport for Plain<T> {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        self.0.start(req, tx)
    }
}

impl<T: Transport> Transport for Sockets<T> {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        self.server.start(req, tx)
    }

    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        let shared = Arc::clone(&self.shared);
        let mut client =
            net::Client::builder().transport(Arc::new(Plain(Arc::clone(&self.server))));
        if let Some(idle) = req.idle {
            client = client.idle_timeout(idle);
        }
        Box::pin(async move {
            if (shared.troubles)(None) == Some(Trouble::Refused) {
                return Err(NetError::Protocol("no upgrade".into()));
            }
            shared.heard().push("+".to_owned());
            Ok(Box::new(Socket {
                shared,
                client: client.build()?,
                req,
                memory: Memory::default(),
                sending: None,
                body: None,
                sse: sse::Sse::default(),
                out: VecDeque::new(),
                ends: None,
                over: None,
            }) as Box<dyn WsTransport>)
        })
    }
}

type Sending = BoxFuture<'static, Result<Result<net::BodyStream, String>, NetError>>;

struct Socket {
    shared: Arc<Shared>,
    client: net::Client,
    req: Prepared,
    memory: Memory,
    /// The response, or an event that tells why there is none.
    sending: Option<Sending>,
    body: Option<net::BodyStream>,
    sse: sse::Sse,
    out: VecDeque<String>,
    /// After so many messages.
    ends: Option<usize>,
    over: Option<NetError>,
}

impl std::fmt::Debug for Socket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socket").finish_non_exhaustive()
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.shared.heard().push("-".to_owned());
    }
}

fn error(code: &str) -> String {
    format!(
        r#"{{"type":"error","status":400,"error":{{"type":"invalid_request_error","code":"{code}","message":"It is {code}."}}}}"#
    )
}

/// The response, or the event that says why there is none.
async fn answer(
    client: net::Client,
    request: net::Request,
) -> Result<Result<net::BodyStream, String>, NetError> {
    let response = client.send(request).await?;
    if response.status.is_success() {
        return Ok(Ok(response.body));
    }
    let status = response.status.as_u16();
    let after = response.headers.get("retry-after");
    let after = after.and_then(|v| v.to_str()).map(str::to_owned);
    let after = after.map_or_else(String::new, |s| {
        format!(r#""headers":{{"retry-after":"{s}"}},"#)
    });
    let body = response.bytes_limited(1 << 20).await?;
    let body = String::from_utf8_lossy(&body);
    let inner = body
        .strip_prefix(r#"{"error":{"#)
        .and_then(|b| b.strip_suffix("}}"));
    let plain = format!(r#""message":{}"#, json::encode(&*body));
    let inner = inner.unwrap_or(&plain);
    Ok(Err(format!(
        r#"{{"type":"error","status":{status},"error":{{{after}{inner}}}}}"#
    )))
}

impl WsTransport for Socket {
    fn send(&mut self, text: bytes::Bytes) -> Result<(), NetError> {
        let text = String::from_utf8_lossy(&text);
        self.shared.heard().push(text.clone().into_owned());
        if let Some(over) = &self.over {
            return Err(over.clone());
        }
        let trouble = (self.shared.troubles)(Some(&text));
        self.ends = match trouble {
            Some(Trouble::Ends(after)) => Some(after),
            _ => None,
        };
        let asks = match trouble {
            Some(Trouble::Forgets) => None,
            Some(Trouble::TooOld) => {
                let old = error("websocket_connection_limit_reached");
                self.out.push_back(old);
                return Ok(());
            }
            _ => self.memory.asks(&text).expect("a message for a server"),
        };
        let Some(body) = asks else {
            self.out.push_back(error("previous_response_not_found"));
            return Ok(());
        };
        let url = self.req.url.as_str().replacen("ws", "http", 1);
        let mut request = net::Request::post(url).body(body).header(SOCKET, "1")?;
        for (name, value) in &self.req.headers {
            let value = value.to_str().expect("text");
            request = request.header(name.as_str(), value)?;
        }
        self.sse = sse::Sse::default();
        self.sending = Some(Box::pin(answer(self.client.clone(), request)));
        Ok(())
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        loop {
            if let Some(over) = &self.over {
                return Poll::Ready(Err(over.clone()));
            }
            if self.ends == Some(0) {
                self.over = Some(NetError::io("the socket is gone"));
                (self.sending, self.body) = (None, None);
                continue;
            }
            if let Some(event) = self.out.pop_front() {
                self.ends = self.ends.map(|n| n - 1);
                let event = self.memory.says(&event);
                return Poll::Ready(Ok(WsMessage::Text(event.into())));
            }
            if let Some(sending) = &mut self.sending {
                let sent = ready!(sending.as_mut().poll(cx));
                self.sending = None;
                match sent {
                    Ok(Ok(body)) => self.body = Some(body),
                    Ok(Err(event)) => self.out.push_back(event),
                    Err(e) => self.over = Some(e),
                }
                continue;
            }
            let Some(body) = &mut self.body else {
                return Poll::Pending;
            };
            match ready!(body.poll_chunk(cx)) {
                Some(Ok(chunk)) => {
                    let out = &mut self.out;
                    let framed = self.sse.push(&chunk, |event| {
                        out.push_back(String::from_utf8_lossy(event).into_owned());
                        Ok::<(), sse::TooLong>(())
                    });
                    framed.expect("events of a fair size");
                }
                Some(Err(e)) => self.over = Some(e),
                None => self.body = None,
            }
        }
    }
}
