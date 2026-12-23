use std::io;

use memchr::memrchr;

use crate::disk::{File, read_exact};

/// The lines of a file, the last one first.
///
/// Read in pieces, not mapped: mapping would be no faster and would kill the
/// process if somebody cut the file off meanwhile (docs/notes/store.md).
#[derive(Debug)]
pub(crate) struct Back<'f> {
    file: &'f dyn File,
    /// Bytes to read at once.
    piece: usize,
    /// `buf[from..to]` is what is read and not given yet, from byte `at` of
    /// the file.
    buf: Vec<u8>,
    from: usize,
    to: usize,
    at: u64,
    done: bool,
}

impl<'f> Back<'f> {
    pub(crate) fn new(file: &'f dyn File, size: u64, piece: usize) -> Self {
        Self {
            file,
            piece,
            buf: Vec::new(),
            from: 0,
            to: 0,
            at: size,
            done: false,
        }
    }

    /// The next line up, without its end, and where it starts. The first is
    /// what follows the file's last line end: nothing, if all was written.
    pub(crate) fn next(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        if self.done {
            return Ok(None);
        }
        let mut unseen = self.to;
        let start = loop {
            if let Some(i) = memrchr(b'\n', &self.buf[self.from..unseen]) {
                break i + 1;
            }
            if self.at == 0 {
                self.done = true;
                break 0;
            }
            unseen = self.more()?;
        };
        let line = self.from + start..self.to;
        self.to = line.start.saturating_sub(1).max(self.from);
        Ok(Some((self.at + start as u64, &self.buf[line])))
    }

    /// Read what comes before; where in `buf` that ends.
    fn more(&mut self) -> io::Result<usize> {
        let have = self.to - self.from;
        // (Twice as much each time a line is longer than that.)
        let more = self.piece.max(have);
        let more = usize::try_from(self.at).map_or(more, |at| at.min(more));
        if self.from < more {
            let size = self.buf.len().max(more + have);
            if size > self.buf.len() {
                let mut buf = vec![0; size];
                buf[size - have..].copy_from_slice(&self.buf[self.from..self.to]);
                self.buf = buf;
            } else {
                self.buf.copy_within(self.from..self.to, size - have);
            }
            (self.from, self.to) = (size - have, size);
        }
        let start = self.from - more;
        let at = self.at - more as u64;
        read_exact(self.file, &mut self.buf[start..self.from], at)?;
        let end = std::mem::replace(&mut self.from, start);
        self.at = at;
        Ok(end)
    }
}
