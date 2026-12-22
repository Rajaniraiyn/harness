//! Server-Sent Events framing: body chunks in, each event's data out.
//!
//! [`Sse`] knows nothing of where the bytes come from or what is in them. An
//! event that lies whole in one chunk, as nearly all do, is handed on as a
//! slice of that chunk; only what a chunk boundary cuts is copied. Event
//! names, ids and comments are dropped: the APIs this serves repeat all of
//! it in the data.
//!
//! ```
//! let mut sse = sse::Sse::default();
//! let mut got = Vec::new();
//! for chunk in ["event: a\ndata: {\"n\"", ":1}\n\n: hi\n\ndata: 2\n\n"] {
//!     sse.push::<sse::TooLong>(chunk.as_bytes(), |data| {
//!         got.push(String::from_utf8_lossy(data).into_owned());
//!         Ok(())
//!     })?;
//! }
//! assert_eq!(got, ["{\"n\":1}", "2"]);
//! # Ok::<_, sse::TooLong>(())
//! ```
#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

#[cfg(test)]
mod verify;

use alloc::vec::Vec;
use core::fmt;

/// An event may not hold more than this (a server that never ends one must
/// not fill memory).
pub const MAX_EVENT: usize = 16 << 20;

/// An event outgrew [`MAX_EVENT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLong;

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server sent an endless event")
    }
}

impl core::error::Error for TooLong {}

/// The state between two chunks.
#[derive(Clone, Debug)]
pub struct Sse {
    /// The start of a line whose end has not arrived.
    line: Vec<u8>,
    /// The open event's data lines, each followed by `\n`.
    data: Vec<u8>,
    /// The last byte was `\r`: a `\n` right after it belongs to it.
    cr: bool,
    /// A line has been read (only the first may start with a BOM).
    begun: bool,
    max: usize,
}

impl Default for Sse {
    fn default() -> Self {
        Self::with_max(MAX_EVENT)
    }
}

impl Sse {
    /// A decoder with its own limit instead of [`MAX_EVENT`].
    pub fn with_max(max: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            cr: false,
            begun: false,
            max,
        }
    }

    /// Feed the next `chunk`; `event` gets the data of each event it ends.
    ///
    /// # Errors
    /// The first error `event` returns, or [`TooLong`]. The stream is
    /// unusable after either.
    pub fn push<E: From<TooLong>>(
        &mut self,
        mut chunk: &[u8],
        mut event: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        // The open event's only data line so far, if it is in this chunk.
        let mut held: Option<&[u8]> = None;
        while let Some(&first) = chunk.first() {
            if core::mem::take(&mut self.cr) && first == b'\n' {
                chunk = &chunk[1..];
                continue;
            }
            let end = memchr::memchr2(b'\n', b'\r', chunk);
            let (part, rest) = chunk.split_at(end.unwrap_or(chunk.len()));
            if self.line.len() + self.data.len() + part.len() > self.max {
                return Err(TooLong.into());
            }
            let Some((&newline, rest)) = rest.split_first() else {
                self.line.extend_from_slice(part);
                break;
            };
            self.cr = newline == b'\r';
            chunk = rest;

            let whole = self.line.is_empty();
            if !whole {
                self.line.extend_from_slice(part);
            }
            let mut line = if whole { part } else { &self.line };
            if !core::mem::replace(&mut self.begun, true) {
                line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            }
            if line.is_empty() {
                if let Some(data) = held.take() {
                    event(data)?;
                } else if let Some((_, data)) = self.data.split_last() {
                    event(data)?;
                    self.data.clear();
                }
            } else if let Some(value) = data_of(line) {
                if whole && held.is_none() && self.data.is_empty() {
                    // `line` is a slice of `part`, which outlives this turn.
                    held = data_of(part.strip_prefix(b"\xef\xbb\xbf").unwrap_or(part));
                } else {
                    keep(&mut self.data, held.take());
                    keep(&mut self.data, Some(value));
                }
            }
            self.line.clear();
        }
        keep(&mut self.data, held);
        Ok(())
    }
}

fn keep(data: &mut Vec<u8>, line: Option<&[u8]>) {
    if let Some(line) = line {
        data.extend_from_slice(line);
        data.push(b'\n');
    }
}

/// The value of a `data` line.
fn data_of(line: &[u8]) -> Option<&[u8]> {
    match line.strip_prefix(b"data")? {
        [] => Some(&[]),
        [b':', b' ', value @ ..] | [b':', value @ ..] => Some(value),
        _ => None,
    }
}
