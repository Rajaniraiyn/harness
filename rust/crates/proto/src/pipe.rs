//! A stream within the process: for a hub of one's own, and for tests.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use os::Conn;

/// Bytes in flight each way before the writer has to wait.
const ROOM: usize = 64 << 10;

/// One direction.
#[derive(Debug, Default)]
struct Way {
    bytes: Vec<u8>,
    closed: bool,
    /// Whoever waits: the reader for bytes, or the writer for room.
    waker: Option<Waker>,
}

fn lock(way: &Mutex<Way>) -> MutexGuard<'_, Way> {
    // (Nothing in here panics half way.)
    way.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Change `way`, then wake who waits for it.
fn wake(mut way: MutexGuard<'_, Way>) {
    let waker = way.waker.take();
    drop(way);
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// One end of a [`pipe`].
#[derive(Debug)]
pub struct Pipe {
    from: Arc<Mutex<Way>>,
    to: Arc<Mutex<Way>>,
}

/// Two ends: what one writes, the other reads.
pub fn pipe() -> (Pipe, Pipe) {
    let (a, b) = (Arc::default(), Arc::default());
    let other = Pipe {
        from: Arc::clone(&b),
        to: Arc::clone(&a),
    };
    (Pipe { from: a, to: b }, other)
}

impl Conn for Pipe {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        let mut way = lock(&self.from);
        let n = way.bytes.len();
        if n == 0 {
            if way.closed {
                return Poll::Ready(Ok(0));
            }
            way.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        buf.append(&mut way.bytes);
        wake(way);
        Poll::Ready(Ok(n))
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let mut way = lock(&self.to);
        if way.closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let n = bytes.len().min(ROOM.saturating_sub(way.bytes.len()));
        if n == 0 {
            way.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        way.bytes.extend_from_slice(&bytes[..n]);
        wake(way);
        Poll::Ready(Ok(n))
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        for way in [&self.from, &self.to] {
            let mut way = lock(way);
            way.closed = true;
            wake(way);
        }
    }
}
