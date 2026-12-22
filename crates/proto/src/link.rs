//! Messages over a byte stream, one a line.

use std::io;
use std::task::{Context, Poll, ready};

use json::{Decode, Encode};
use os::Conn;

/// The longest line taken: more is no message but a mistake.
pub const MAX_LINE: usize = 64 << 20;
/// Buffer kept from one message to the next.
const KEEP: usize = 64 << 10;

/// A stream of messages, both ways.
///
/// Sending only appends to a buffer: [`poll_flush`](Self::poll_flush) writes
/// it, and [`backlog`](Self::backlog) tells who does not read.
pub struct Link {
    conn: Box<dyn Conn>,
    /// What arrived; `..taken` is done with, `taken..seen` has no line end.
    input: Vec<u8>,
    taken: usize,
    seen: usize,
    /// What is to be written; `..sent` is.
    output: Vec<u8>,
    sent: usize,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("unread", &(self.input.len() - self.taken))
            .field("backlog", &self.backlog())
            .finish_non_exhaustive()
    }
}

impl Link {
    /// Talk over `conn`.
    pub fn new(conn: Box<dyn Conn>) -> Self {
        Self {
            conn,
            input: Vec::new(),
            taken: 0,
            seen: 0,
            output: Vec::new(),
            sent: 0,
        }
    }

    /// Queue `message`.
    pub fn send(&mut self, message: &impl Encode) {
        self.send_line(&json::encode(message));
    }

    /// Queue an encoded message (to send one to many).
    pub fn send_line(&mut self, json: &str) {
        debug_assert!(!json.contains('\n'), "one line a message");
        self.output.extend_from_slice(json.as_bytes());
        self.output.push(b'\n');
    }

    /// Bytes not written yet.
    pub fn backlog(&self) -> usize {
        self.output.len() - self.sent
    }

    /// Write what is queued; ready when all is.
    ///
    /// # Errors
    /// The stream broke.
    pub fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.backlog() > 0 {
            match ready!(self.conn.poll_write(cx, &self.output[self.sent..]))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                n => self.sent += n,
            }
        }
        self.output.clear();
        self.output.shrink_to(KEEP);
        self.sent = 0;
        Poll::Ready(Ok(()))
    }

    /// The next message; `None` when the other end closed.
    ///
    /// # Errors
    /// The stream broke, or what came is no `T`.
    pub fn poll_next<T: for<'a> Decode<'a>>(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<Option<T>>> {
        let bad = |why: String| Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, why)));
        loop {
            if let Some(n) = self.input[self.seen..].iter().position(|&b| b == b'\n') {
                let line = self.taken..self.seen + n;
                self.taken = line.end + 1;
                self.seen = self.taken;
                let Ok(line) = str::from_utf8(&self.input[line]) else {
                    return bad("not UTF-8".to_owned());
                };
                return match json::decode(line) {
                    Ok(message) => Poll::Ready(Ok(Some(message))),
                    Err(e) => bad(e.to_string()),
                };
            }
            self.input.drain(..self.taken);
            self.taken = 0;
            self.seen = self.input.len();
            if self.input.is_empty() {
                self.input.shrink_to(KEEP);
            }
            if self.input.len() > MAX_LINE {
                return bad("the message is too long".to_owned());
            }
            if ready!(self.conn.poll_read(cx, &mut self.input))? == 0 {
                return if self.input.is_empty() {
                    Poll::Ready(Ok(None))
                } else {
                    Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
                };
            }
        }
    }
}
