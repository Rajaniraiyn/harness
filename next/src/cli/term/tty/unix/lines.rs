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
        loop {
            if let Some(line) = self.split.next_line() {
                return Poll::Ready(Some(line));
            }
            if self.split.ended {
                return Poll::Ready(None);
            }
            match ready!(self.source.poll_fill(cx, &mut self.split.buf)) {
                Ok(0) => self.split.ended = true,
                Ok(_) => {}
                Err(error) => {
                    self.split.ended = true;
                    self.split.buf.clear();
                    return Poll::Ready(Some(Err(error)));
                }
            }
        }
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

/// Bytes in, lines out: the part of `Lines` that needs no OS.
#[derive(Debug, Default)]
struct Splitter {
    buf: Vec<u8>,
    /// Start of the first line not yet taken.
    at: usize,
    /// Where the search for a line end resumes: nothing in `at..scanned` has one, so a long
    /// line is scanned once however many reads it spans.
    scanned: usize,
    /// No more bytes will come: an unterminated rest is a line.
    ended: bool,
}

impl Splitter {
    /// The next line without its `\n` or `\r\n`, if the bytes hold one. Invalid UTF-8 is
    /// `InvalidData`, and the line is consumed.
    fn next_line(&mut self) -> Option<io::Result<String>> {
        let end = match memchr::memchr(b'\n', &self.buf[self.scanned..]) {
            Some(i) => self.scanned + i,
            None if self.ended && self.at < self.buf.len() => self.buf.len(),
            None => {
                // Taken lines are dead weight once the next read arrives.
                self.buf.drain(..self.at);
                self.at = 0;
                self.scanned = self.buf.len();
                return None;
            }
        };
        let line = &self.buf[self.at..end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = String::from_utf8(line.to_vec()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "a line of input is not UTF-8")
        });
        self.at = (end + 1).min(self.buf.len());
        self.scanned = self.at;
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Lines = Vec<Result<String, io::ErrorKind>>;

    /// Feeds `chunks` one at a time, taking every line available after each.
    /// Whether the input has ended after the last chunk.
    #[derive(Clone, Copy)]
    enum Input {
        Open,
        Ended,
    }

    fn split(chunks: &[&[u8]], input: Input) -> Lines {
        let mut split = Splitter::default();
        let mut out = Vec::new();
        for chunk in chunks {
            split.buf.extend_from_slice(chunk);
            while let Some(line) = split.next_line() {
                out.push(line.map_err(|e| e.kind()));
            }
        }
        split.ended = matches!(input, Input::Ended);
        while let Some(line) = split.next_line() {
            out.push(line.map_err(|e| e.kind()));
        }
        out
    }

    fn ok(lines: &[&str]) -> Lines {
        lines.iter().map(|line| Ok((*line).to_owned())).collect()
    }

    #[test]
    fn lines_lose_their_line_end() {
        assert_eq!(
            split(&[b"a\nb\r\n\nc\n"], Input::Ended),
            ok(&["a", "b", "", "c"])
        );
    }

    #[test]
    fn a_final_unterminated_line_is_a_line_only_at_the_end() {
        assert_eq!(split(&[b"a\nlast"], Input::Open), ok(&["a"]));
        assert_eq!(split(&[b"a\nlast"], Input::Ended), ok(&["a", "last"]));
        assert_eq!(split(&[b""], Input::Ended), ok(&[]));
    }

    #[test]
    fn a_line_split_across_reads_is_whole() {
        assert_eq!(
            split(&[b"he", b"llo\r", b"\nwor", b"ld\n"], Input::Ended),
            ok(&["hello", "world"])
        );
    }

    #[test]
    fn invalid_utf8_fails_that_line_only() {
        assert_eq!(
            split(&[b"ok\n\xff\xfe\nafter\n"], Input::Ended),
            vec![
                Ok("ok".to_owned()),
                Err(io::ErrorKind::InvalidData),
                Ok("after".to_owned())
            ]
        );
    }

    #[test]
    fn a_long_line_is_scanned_once() {
        let mut split = Splitter::default();
        for _ in 0..1000 {
            split.buf.extend_from_slice(&[b'x'; 100]);
            assert!(split.next_line().is_none(), "no line end yet");
            assert_eq!(
                split.scanned,
                split.buf.len(),
                "the next scan resumes at the end"
            );
        }
        split.buf.push(b'\n');
        let line = split.next_line().and_then(Result::ok);
        assert_eq!(line.map(|line| line.len()), Some(100_000));
    }
}
