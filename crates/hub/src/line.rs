//! A line to a server that remembers what it last said there: a `WebSocket`
//! on which each request has only what is new ([`llm::socket`]).
//!
//! The conversation's log is the only truth, and nobody tells the line when
//! it changes. The line knows the last reply's id and a hash of the whole
//! request which that answered, with the address and the headers. Only a
//! request that has both, in this order, goes on there; any other gets a new
//! line, and says everything.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use llm::socket::{Heard, heard};
use llm::{Error, Request};
use net::WsMessage;

use crate::host::{failed, headed};

/// How long a line stays open after a turn, for an answer that comes at once.
/// (Windows sends a sign of life every 30 s, for which the machine wakes.)
pub(crate) const LINGER: Duration = Duration::from_secs(25);

/// A conversation's, between two requests.
#[derive(Default)]
pub(crate) struct Line {
    open: Option<Open>,
    /// There is none to be had: something on the way, or the server, takes
    /// only plain requests.
    pub(crate) none: bool,
}

struct Open {
    socket: net::WsConnection,
    /// The last reply's id,
    reply: String,
    /// and what it answered ([`hash`]).
    asked: u64,
}

impl Line {
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn hang_up(&mut self) {
        self.open = None;
    }
}

pub(crate) fn lock(line: &Mutex<Line>) -> MutexGuard<'_, Line> {
    line.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hash(request: &Request, said: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    (&request.url, &request.headers, said).hash(&mut hash);
    hash.finish()
}

/// Ask over `line`, or a new one; `None` if there is none, and nothing was
/// asked. The reply has begun then, or failed: it is an event of its own.
pub(crate) async fn ask(
    client: &net::Client,
    request: &mut Request,
    line: &Arc<Mutex<Line>>,
) -> Result<Option<Reply>, Error> {
    let mut open = {
        let mut line = lock(line);
        let open = line.open.take();
        if request.socket.is_none() || line.none {
            return Ok(None);
        }
        open
    };
    // (One that ended by itself did not hear the request yet.)
    open = open.filter(|open| {
        let follows = request.follows();
        follows.is_some_and(|(id, said)| open.reply == id && open.asked == hash(request, said))
    });
    let mut known = open.and_then(|mut open| open.socket.rest().then_some(open.socket));
    let asked = hash(request, request.says());
    loop {
        let goes_on = known.is_some();
        let rest = |socket| Some((socket, request.rest()?));
        let (mut socket, message) = if let Some(both) = known.take().and_then(rest) {
            both
        } else {
            let to = headed(net::Request::get(&*request.url), request)?;
            match client.connect_ws(to).await {
                Ok(socket) => (socket, request.whole()),
                Err(_) => return Ok(None),
            }
        };
        socket.send(message).map_err(failed)?;
        let first = socket.recv().await.map_err(failed)?;
        if goes_on && text(&first).is_some_and(|text| heard(text) == Heard::Stale) {
            continue;
        }
        return Ok(Some(Reply {
            socket: Some(socket),
            first: Some(first),
            asked,
            line: Arc::clone(line),
        }));
    }
}

fn text(message: &WsMessage) -> Option<&str> {
    match message {
        WsMessage::Text(text) => str::from_utf8(text).ok(),
        _ => None,
    }
}

/// A reply on its way. Dropped before its end it closes the line: there is no
/// other way to stop it.
pub(crate) struct Reply {
    /// Until the end.
    socket: Option<net::WsConnection>,
    first: Option<WsMessage>,
    asked: u64,
    /// Where the socket goes then.
    line: Arc<Mutex<Line>>,
}

impl Reply {
    /// Its events, each framed as in a response's body.
    pub(crate) fn poll_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<bytes::Bytes, Error>>> {
        let Some(socket) = &mut self.socket else {
            return Poll::Ready(None);
        };
        let message = match self.first.take() {
            Some(first) => first,
            None => ready!(socket.poll_recv(cx)).map_err(failed)?,
        };
        // (Else it closes.)
        let Some(text) = text(&message) else {
            self.socket = None;
            return Poll::Ready(None);
        };
        let heard = heard(text);
        if heard != Heard::More {
            let socket = self.socket.take();
            if let Heard::Reply(reply) = heard
                && let Some(mut socket) = socket
                && socket.rest()
            {
                lock(&self.line).open = Some(Open {
                    socket,
                    reply,
                    asked: self.asked,
                });
            }
        }
        let mut chunk = Vec::with_capacity(text.len() + 8);
        chunk.extend_from_slice(b"data: ");
        // (A line break can only be between two tokens.)
        let blank = |b: u8| if b.is_ascii_control() { b' ' } else { b };
        chunk.extend(text.bytes().map(blank));
        chunk.extend_from_slice(b"\n\n");
        Poll::Ready(Some(Ok(chunk.into())))
    }
}
