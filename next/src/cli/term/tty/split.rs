//! Bytes in, lines out: the part of `Lines` that needs no OS. Each OS supplies only the byte
//! source, as the `fill` of [`Splitter::poll_line`].

use std::{
    io,
    task::{Context, Poll, ready},
};

/// The longest line, in bytes. A longer one is an `InvalidData` error (its rest is skipped
/// through its line end): input without line ends, such as `/dev/zero`, must not grow memory
/// without bound.
const MAX_LINE: usize = 1 << 20;

/// Lines out of the bytes a source appends to the buffer.
#[derive(Debug, Default)]
pub(super) struct Splitter {
    buf: Vec<u8>,
    /// Start of the first line not yet taken.
    at: usize,
    /// Where the search for a line end resumes: nothing in `at..scanned` has one, so a long
    /// line is scanned once however many reads it spans.
    scanned: usize,
    /// No more bytes will come: an unterminated rest is a line.
    ended: bool,
    /// Inside a line that was too long: its bytes are dropped up to the next line end.
    skipping: bool,
}

impl Splitter {
    /// The next line, `Ready(None)` at the end of the input.
    ///
    /// `fill` appends what it read to the buffer and returns how many bytes: `Ready(Ok(0))`
    /// is the end of the input. A read error is yielded once and ends the stream, with the
    /// unfinished line dropped. A line that is not UTF-8, or is longer than [`MAX_LINE`], is
    /// an `InvalidData` item of its own and the stream goes on with the next line.
    pub(super) fn poll_line(
        &mut self,
        cx: &mut Context<'_>,
        mut fill: impl FnMut(&mut Context<'_>, &mut Vec<u8>) -> Poll<io::Result<usize>>,
    ) -> Poll<Option<io::Result<String>>> {
        loop {
            if let Some(line) = self.next_line() {
                return Poll::Ready(Some(line));
            }
            if self.ended {
                return Poll::Ready(None);
            }
            match ready!(fill(cx, &mut self.buf)) {
                Ok(0) => self.ended = true,
                Ok(_) => {}
                Err(error) => {
                    self.ended = true;
                    self.buf.clear();
                    (self.at, self.scanned) = (0, 0);
                    return Poll::Ready(Some(Err(error)));
                }
            }
        }
    }

    /// The next line without its `\n` or `\r\n`, if the bytes hold one.
    fn next_line(&mut self) -> Option<io::Result<String>> {
        loop {
            let found = memchr::memchr(b'\n', &self.buf[self.scanned..]).map(|i| self.scanned + i);
            let Some(end) = found.or_else(|| {
                (self.ended && !self.skipping && self.at < self.buf.len()).then_some(self.buf.len())
            }) else {
                // Taken lines are dead weight once the next read arrives.
                self.buf.drain(..self.at);
                self.at = 0;
                let long = !self.skipping && self.buf.len() > MAX_LINE;
                if long || self.skipping {
                    self.buf.clear();
                    self.skipping = true;
                }
                self.scanned = self.buf.len();
                return long.then(too_long);
            };
            let start = self.at;
            self.at = (end + 1).min(self.buf.len());
            self.scanned = self.at;
            if std::mem::take(&mut self.skipping) {
                // The end of a line that was reported already.
                continue;
            }
            let line = &self.buf[start..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            return Some(if line.len() > MAX_LINE {
                too_long()
            } else {
                String::from_utf8(line.to_vec()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "a line of input is not UTF-8")
                })
            });
        }
    }
}

fn too_long() -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "a line of input is too long",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Lines = Vec<Result<String, io::ErrorKind>>;

    /// Whether the input has ended after the last chunk.
    #[derive(Clone, Copy)]
    enum Input {
        Open,
        Ended,
    }

    fn taken(split: &mut Splitter, out: &mut Lines) {
        out.extend(std::iter::from_fn(|| split.next_line()).map(|line| line.map_err(|e| e.kind())));
    }

    fn split(chunks: &[&[u8]], input: Input) -> Lines {
        let mut split = Splitter::default();
        let mut out = Vec::new();
        for chunk in chunks {
            split.buf.extend_from_slice(chunk);
            taken(&mut split, &mut out);
        }
        split.ended = matches!(input, Input::Ended);
        taken(&mut split, &mut out);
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
        assert_eq!(split(&[b"a\n"], Input::Ended), ok(&["a"]));
    }

    #[test]
    fn a_line_split_across_reads_is_whole_in_any_chunking() {
        let text = b"one\r\ntwo\n\nlast\r";
        for size in 1..=text.len() {
            let chunks: Vec<&[u8]> = text.chunks(size).collect();
            assert_eq!(
                split(&chunks, Input::Ended),
                ok(&["one", "two", "", "last"]),
                "chunks of {size}"
            );
        }
    }

    #[test]
    fn invalid_utf8_fails_that_line_only() {
        let bad = Err(io::ErrorKind::InvalidData);
        let want = vec![Ok("ok".to_owned()), bad.clone(), Ok("after".to_owned())];
        assert_eq!(split(&[b"ok\n\xff\xfe\nafter\n"], Input::Ended), want);
        // The last line, unterminated, is no different.
        assert_eq!(
            split(&[b"ok\nlast\xff"], Input::Ended),
            vec![Ok("ok".to_owned()), bad]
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

    #[test]
    fn a_line_over_the_cap_is_one_error_and_its_rest_is_skipped() {
        let bad = Err(io::ErrorKind::InvalidData);
        let mut split = Splitter::default();
        let mut got = Vec::new();
        // No line end in sight: the error comes once the cap is passed, and the buffer stays
        // bounded however much more arrives.
        for _ in 0..4 {
            split.buf.extend_from_slice(&vec![b'x'; MAX_LINE / 2 + 1]);
            taken(&mut split, &mut got);
            assert!(split.buf.len() <= MAX_LINE / 2 + 1);
        }
        assert_eq!(got, vec![bad.clone()]);
        split.buf.extend_from_slice(b"tail\nnext\n");
        taken(&mut split, &mut got);
        assert_eq!(got, [bad.clone(), Ok("next".to_owned())]);
        // A long line that arrives whole with its end is the same single error.
        let mut whole = vec![b'y'; MAX_LINE + 1];
        whole.extend_from_slice(b"\nok\n");
        assert_eq!(split_all(&whole), vec![bad, Ok("ok".to_owned())]);
        // Skipping does not turn an unterminated rest at the end into a line.
        let mut rest = Splitter::default();
        rest.buf.extend_from_slice(&vec![b'z'; MAX_LINE + 1]);
        assert!(rest.next_line().is_some_and(|line| line.is_err()));
        rest.buf.extend_from_slice(b"more");
        rest.ended = true;
        assert!(rest.next_line().is_none());
    }

    fn split_all(bytes: &[u8]) -> Lines {
        split(&[bytes], Input::Ended)
    }

    #[test]
    fn a_read_error_ends_the_stream_after_it_is_yielded() {
        let mut split = Splitter::default();
        let mut reads = 0;
        let mut poll = |split: &mut Splitter| {
            let mut cx = Context::from_waker(std::task::Waker::noop());
            split.poll_line(&mut cx, |_, buf| {
                reads += 1;
                if reads == 1 {
                    buf.extend_from_slice(b"a\npart");
                    Poll::Ready(Ok(6))
                } else {
                    Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
                }
            })
        };
        assert!(matches!(poll(&mut split), Poll::Ready(Some(Ok(line))) if line == "a"));
        let failed = poll(&mut split);
        assert!(
            matches!(failed, Poll::Ready(Some(Err(error))) if error.kind() == io::ErrorKind::BrokenPipe)
        );
        let after = poll(&mut split);
        assert!(
            matches!(after, Poll::Ready(None)),
            "no partial line after an error"
        );
    }
}
