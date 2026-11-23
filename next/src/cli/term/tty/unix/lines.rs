//! Piped or redirected stdin as lines: the descriptor's readiness through `rt` when epoll can
//! poll it (a pipe, a socket, a tty), and `rt::work` reads when it cannot (a regular file,
//! `/dev/null`: epoll refuses them, which `rt` reports as `Unsupported`).

use std::{
    future::Future,
    io::{self, Read, Stdin},
    pin::Pin,
    task::{Context, Poll, ready},
};

use harness::rt::{Interest, Qos, Ready, Work};
use rustix::{io::Errno, stdio::stdin};

use crate::cli::term::tty::split::Splitter;

/// What one `rt::work` read returns.
type Chunk = io::Result<Vec<u8>>;

/// How many bytes one pool read takes.
const CHUNK: usize = 1 << 16;

/// Lines of stdin as a poll-driven reader (see `tty::Lines`).
#[derive(Debug)]
pub(in crate::cli::term::tty) struct Lines {
    source: Source,
    split: Splitter,
}

#[derive(Debug)]
enum Source {
    /// One `read` per readiness: the wait re-arms level-triggered, so what is left reports
    /// again. `EAGAIN` (a descriptor someone else made nonblocking) just waits again.
    Wait(Ready<Stdin>),
    /// The read in flight, if any.
    Work(Option<Work<Chunk>>),
}

impl Lines {
    /// Starts reading stdin.
    pub(in crate::cli::term::tty) fn new() -> io::Result<Self> {
        let source = match Ready::new(io::stdin(), Interest::Read, Qos::Interactive) {
            Ok(ready) => Source::Wait(ready),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Source::Work(None),
            Err(error) => return Err(error),
        };
        Ok(Self {
            source,
            split: Splitter::default(),
        })
    }

    /// The next line, `None` at the end of input.
    pub(in crate::cli::term::tty) fn poll_line(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<String>>> {
        let Self { source, split } = self;
        split.poll_line(cx, |cx, buf| source.poll_fill(cx, buf))
    }
}

impl Source {
    /// Appends what was read to `buf`: `Ready(Ok(0))` at the end of input.
    fn poll_fill(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        match self {
            Self::Wait(wait) => {
                let mut chunk = [0u8; 8192];
                loop {
                    ready!(wait.poll_ready(cx))?;
                    match rustix::io::read(stdin(), &mut chunk) {
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            return Poll::Ready(Ok(n));
                        }
                        Err(Errno::AGAIN | Errno::INTR) => {}
                        Err(error) => return Poll::Ready(Err(error.into())),
                    }
                }
            }
            Self::Work(job) => {
                let work = match &mut *job {
                    Some(work) => work,
                    slot @ None => slot.insert(rt::work(Qos::Interactive, read_chunk)?),
                };
                let result = ready!(Pin::new(work).poll(cx));
                *job = None;
                let chunk = result?;
                buf.extend_from_slice(&chunk);
                Poll::Ready(Ok(chunk.len()))
            }
        }
    }
}

/// One blocking read of stdin, on a pool thread.
fn read_chunk() -> Chunk {
    let mut chunk = vec![0; CHUNK];
    let n = loop {
        match io::stdin().read(&mut chunk) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => break result?,
        }
    };
    chunk.truncate(n);
    Ok(chunk)
}
