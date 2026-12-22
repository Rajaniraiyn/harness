//! A stream to the hub that cuts what goes through it anywhere, and is late
//! at times.

use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use crate::rng::Rng;

/// See the module docs.
#[derive(Debug)]
pub struct SimConn {
    inner: proto::Pipe,
    rng: Rng,
    /// Read from `inner`, not handed over yet.
    held: Vec<u8>,
    late: Option<rt::Sleep>,
}

impl SimConn {
    /// `inner`, disturbed as `rng` says.
    pub fn new(inner: proto::Pipe, rng: Rng) -> Self {
        Self {
            inner,
            rng,
            held: Vec::new(),
            late: None,
        }
    }

    /// How much of `n` bytes goes through at once.
    fn cut(&mut self, n: usize) -> usize {
        if n > 1 && self.rng.chance(1, 4) {
            self.rng.urange(1, n)
        } else {
            n
        }
    }
}

impl os::Conn for SimConn {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        if let Some(late) = &mut self.late {
            ready!(Pin::new(late).poll(cx));
            self.late = None;
        }
        if self.held.is_empty() {
            let n = ready!(os::Conn::poll_read(&mut self.inner, cx, &mut self.held))?;
            if n == 0 {
                return Poll::Ready(Ok(0));
            }
            if self.rng.chance(1, 8) {
                let us = self.rng.urange(1, 500);
                let late = self
                    .late
                    .insert(rt::sleep(Duration::from_micros(us as u64)));
                ready!(Pin::new(late).poll(cx));
                self.late = None;
            }
        }
        let n = self.cut(self.held.len());
        buf.extend(self.held.drain(..n));
        Poll::Ready(Ok(n))
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let n = self.cut(bytes.len());
        os::Conn::poll_write(&mut self.inner, cx, &bytes[..n])
    }
}
