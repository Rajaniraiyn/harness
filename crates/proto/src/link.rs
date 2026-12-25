//! Messages over a byte stream, each behind its length.

use std::io;
use std::ops::Range;
use std::task::{Context, Poll, ready};

use os::Conn;

use crate::wire::{Wire, read};

/// The longest message taken: more is none but a mistake.
const MAX: usize = 64 << 20;
/// Buffer kept from one message to the next: what is read at once.
const KEEP: usize = 8 << 10;

/// A stream of messages, both ways.
///
/// Sending only appends to a buffer: [`poll_flush`](Self::poll_flush) writes
/// it, and [`backlog`](Self::backlog) tells who does not read.
pub struct Link {
    conn: Box<dyn Conn>,
    /// What arrived; `..taken` is done with.
    input: Vec<u8>,
    taken: usize,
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

fn bad(why: &'static str) -> io::Error {
    os::error(io::ErrorKind::InvalidData, why)
}

/// What is ahead of a message of `len` bytes. (One too long to say is too
/// long to be taken.)
fn length(len: usize) -> [u8; 4] {
    u32::try_from(len).unwrap_or(u32::MAX).to_le_bytes()
}

impl Link {
    /// Talk over `conn`.
    pub fn new(conn: Box<dyn Conn>) -> Self {
        Self {
            conn,
            input: Vec::new(),
            taken: 0,
            output: Vec::new(),
            sent: 0,
        }
    }

    /// Queue `message`.
    pub fn send(&mut self, message: &impl Wire) {
        let start = self.output.len();
        self.output.extend_from_slice(&[0; 4]);
        message.put(&mut self.output);
        let len = length(self.output.len() - start - 4);
        self.output[start..start + 4].copy_from_slice(&len);
    }

    /// Queue a written message (to send one to many).
    pub fn send_written(&mut self, message: &[u8]) {
        self.output.extend_from_slice(&length(message.len()));
        self.output.extend_from_slice(message);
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
    pub fn poll_next<T: Wire>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<T>>> {
        let Some(message) = ready!(self.poll_message(cx))? else {
            return Poll::Ready(Ok(None));
        };
        let message = read(&self.input[message]).ok_or_else(|| bad("not a message"))?;
        Poll::Ready(Ok(Some(message)))
    }

    /// Where the next message is in the input; it is done with.
    fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Range<usize>>>> {
        loop {
            if let Some((len, rest)) = self.input[self.taken..].split_first_chunk() {
                let len = u32::from_le_bytes(*len) as usize;
                if len > MAX {
                    return Poll::Ready(Err(bad("the message is too long")));
                }
                if len <= rest.len() {
                    let start = self.taken + 4;
                    self.taken = start + len;
                    return Poll::Ready(Ok(Some(start..self.taken)));
                }
            }
            self.input.drain(..self.taken);
            self.taken = 0;
            if self.input.is_empty() {
                self.input.shrink_to(KEEP);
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
