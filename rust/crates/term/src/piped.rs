//! Non-interactive streams (stdin or stdout is not a terminal): whatever
//! arrives on the input is delivered as [`TermEvent::Bytes`], then
//! [`TermEvent::Closed`] at end of input. Reads run on `rt::spawn_blocking`
//! (pipes, files and sockets alike); no escapes are ever written.

use std::future::Future as _;
use std::io::{self, Read, Write};
use std::task::{Context, Poll};

use os::{TermEvent, Terminal};

/// One blocking read's size.
const CHUNK: usize = 64 << 10;

/// Plain fds; on Windows std's streams, which speak UTF-16 to a console when
/// only the other end is redirected.
#[cfg(unix)]
use std::fs::{File as Reader, File as Writer};
#[cfg(windows)]
use std::io::{Stdin as Reader, Stdout as Writer};

type ReadResult = (Reader, Vec<u8>, io::Result<usize>);

/// The input reader, either here or out on a blocking read.
enum State {
    Idle(Reader),
    Reading(rt::JoinHandle<ReadResult>),
    Closed,
}

pub(crate) struct Piped {
    state: State,
    out: Writer,
}

impl std::fmt::Debug for Piped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Idle(_) => "idle",
            State::Reading(_) => "reading",
            State::Closed => "closed",
        };
        f.debug_struct("Piped")
            .field("state", &state)
            .finish_non_exhaustive()
    }
}

impl Piped {
    pub(crate) fn new(input: Reader, out: Writer) -> Self {
        Self {
            state: State::Idle(input),
            out,
        }
    }
}

impl Terminal for Piped {
    fn is_interactive(&self) -> bool {
        false
    }

    /// Cancel-safe: a read in flight stays in `self` and is picked up by the
    /// next poll.
    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        loop {
            match std::mem::replace(&mut self.state, State::Closed) {
                State::Closed => return Poll::Ready(Ok(TermEvent::Closed)),
                State::Idle(mut input) => {
                    self.state = State::Reading(rt::spawn_blocking(move || {
                        let mut buf = vec![0; CHUNK];
                        let r = loop {
                            match input.read(&mut buf) {
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                r => break r,
                            }
                        };
                        (input, buf, r)
                    }));
                }
                State::Reading(mut job) => {
                    let Poll::Ready((input, mut buf, r)) = std::pin::Pin::new(&mut job).poll(cx)
                    else {
                        self.state = State::Reading(job);
                        return Poll::Pending;
                    };
                    return Poll::Ready(match r {
                        Ok(0) => Ok(TermEvent::Closed),
                        Ok(n) => {
                            buf.truncate(n);
                            self.state = State::Idle(input);
                            Ok(TermEvent::Bytes(buf))
                        }
                        // A broken pipe on input reads as its end.
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(TermEvent::Closed),
                        Err(e) => {
                            self.state = State::Idle(input);
                            Err(e)
                        }
                    });
                }
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.out.flush()
    }
}
