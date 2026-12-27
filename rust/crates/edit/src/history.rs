//! Recall of submitted lines: Up / Down step through them (the line being
//! edited when recall began comes back past the newest), reverse incremental
//! search, and a pure persistence format.
//!
//! ## Persistence format
//!
//! UTF-8 text, one entry per line, oldest first. In an entry `\` is written
//! `\\`, a line break `\n`, and a leading `#` `\#`; lines starting with `#`
//! are comments (the first line is a `# harness history v1` header). Files
//! may be appended to with [`History::encode_entry`]. [`History::from_bytes`]
//! accepts any bytes: invalid UTF-8 is replaced, `\r` before a line end is
//! dropped, unknown escapes are kept literally, and the usual bounds apply
//! (only the newest entries that fit are decoded).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use crate::buffer::one_break;

/// Entries kept.
pub const MAX_ENTRIES: usize = 1000;
/// Bytes kept across entries (the newest entry is always kept, whatever its size).
pub const MAX_BYTES: usize = 1 << 20;
/// First line written by [`History::to_bytes`].
pub const HEADER: &str = "# harness history v1\n";

/// Submitted lines, oldest first, and where recall stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    entries: VecDeque<String>,
    /// Total length of `entries`.
    bytes: usize,
    /// The entry shown; `entries.len()` is the draft.
    at: usize,
    /// The line being edited when recall began.
    draft: String,
}

impl History {
    /// An empty history.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries, oldest first.
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.entries.iter().map(String::as_str)
    }

    /// Entry `i` (0 = oldest).
    pub fn get(&self, i: usize) -> Option<&str> {
        self.entries.get(i).map(String::as_str)
    }

    /// Index of the entry being shown (`len()` = the draft).
    pub fn position(&self) -> usize {
        self.at
    }

    /// A new line: recall starts again from the newest entry.
    pub fn rewind(&mut self) {
        self.at = self.entries.len();
        self.draft.clear();
    }

    /// Remember a submitted line, unless empty or a repeat of the newest; the
    /// oldest go once over [`MAX_ENTRIES`] or [`MAX_BYTES`]. Line ends are
    /// normalized to `\n`. The entry it made, if it did.
    pub fn push(&mut self, line: &str) -> Option<&str> {
        let line = one_break(line);
        if line.is_empty() || self.entries.back().is_some_and(|last| *last == *line) {
            return None;
        }
        let at_draft = self.at >= self.entries.len();
        self.bytes += line.len();
        self.entries.push_back(line.into_owned());
        let mut dropped = 0;
        while self.entries.len() > 1 && (self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES)
        {
            if let Some(old) = self.entries.pop_front() {
                self.bytes -= old.len();
                dropped += 1;
            }
        }
        self.at = if at_draft {
            self.entries.len()
        } else {
            self.at.saturating_sub(dropped)
        };
        self.entries.back().map(String::as_str)
    }

    /// The entry one step older (`up`) or newer from the one shown; `None`
    /// past either end. `editing` (what the buffer holds) becomes the draft
    /// when recall leaves it; stepping past the newest yields the draft.
    pub fn step(&mut self, up: bool, editing: &str) -> Option<&str> {
        if up {
            if self.at == 0 {
                return None;
            }
            if self.at >= self.entries.len() {
                self.draft.clear();
                self.draft.push_str(editing);
            }
            self.at = self.at.min(self.entries.len()) - 1;
        } else {
            if self.at >= self.entries.len() {
                return None;
            }
            self.at += 1;
        }
        Some(
            self.entries
                .get(self.at)
                .map_or(self.draft.as_str(), String::as_str),
        )
    }

    /// Show entry `i` (a search hit): like stepping there, so Up / Down
    /// continue from it and the draft is kept.
    pub fn recall(&mut self, i: usize, editing: &str) -> Option<&str> {
        if i >= self.entries.len() {
            return None;
        }
        if self.at >= self.entries.len() {
            self.draft.clear();
            self.draft.push_str(editing);
        }
        self.at = i;
        self.get(i)
    }

    /// The newest entry older than `before` containing `query`, and the
    /// byte offset of its last occurrence.
    pub fn find_back(&self, query: &str, before: usize) -> Option<(usize, usize)> {
        let before = before.min(self.entries.len());
        self.entries
            .range(..before)
            .enumerate()
            .rev()
            .find_map(|(i, e)| e.rfind(query).map(|at| (i, at)))
    }

    // ── persistence ────────────────────────────────────────────────────────

    /// Append one entry line in the persistence format (for append-only files).
    pub fn encode_entry(line: &str, out: &mut Vec<u8>) {
        if line.starts_with('#') {
            out.push(b'\\');
        }
        for run in line.as_bytes().split_inclusive(|b| b"\\\n\r".contains(b)) {
            let (escape, plain): (&[u8], _) = match run {
                [plain @ .., b'\\'] => (b"\\\\", plain),
                [plain @ .., b'\n'] => (b"\\n", plain),
                _ => (b"", run.trim_suffix(b"\r")),
            };
            out.extend_from_slice(plain);
            out.extend_from_slice(escape);
        }
        out.push(b'\n');
    }

    /// The whole history in the persistence format.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER.len() + self.bytes + self.entries.len() * 2);
        out.extend_from_slice(HEADER.as_bytes());
        for e in &self.entries {
            Self::encode_entry(e, &mut out);
        }
        out
    }

    fn decode_line(line: &[u8]) -> Option<String> {
        let line = line.trim_suffix(b"\r");
        if line.is_empty() || line[0] == b'#' {
            return None;
        }
        let mut out = Vec::with_capacity(line.len());
        let mut i = 0;
        while i < line.len() {
            match (line[i], line.get(i + 1)) {
                (b'\\', Some(b'\\')) => out.push(b'\\'),
                (b'\\', Some(b'n')) => out.push(b'\n'),
                (b'\\', Some(b'#')) if i == 0 => out.push(b'#'),
                (b, _) => {
                    out.push(b);
                    i += 1;
                    continue;
                }
            }
            i += 2;
        }
        let s = String::from_utf8_lossy_owned(out);
        let s = one_break(&s).into_owned();
        (!s.is_empty()).then_some(s)
    }

    /// Decode a persisted history (any bytes; see the module docs). Only the
    /// newest entries within the bounds are decoded, from the end backwards.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut newest_first: Vec<String> = Vec::new();
        let mut total = 0;
        for line in bytes.split(|&b| b == b'\n').rev() {
            let Some(e) = Self::decode_line(line) else {
                continue;
            };
            if newest_first.last() == Some(&e) {
                continue;
            }
            if !newest_first.is_empty()
                && (newest_first.len() == MAX_ENTRIES || total + e.len() > MAX_BYTES)
            {
                break;
            }
            total += e.len();
            newest_first.push(e);
        }
        let entries: VecDeque<String> = newest_first.into_iter().rev().collect();
        Self {
            at: entries.len(),
            entries,
            bytes: total,
            draft: String::new(),
        }
    }

    /// Assert invariant 17's structural part (bounds, no empty or adjacent
    /// duplicate entries, no `\r`, accounting, position in range).
    ///
    /// # Panics
    /// When an invariant is broken (a bug).
    pub fn check(&self) {
        let n = self.entries.len();
        assert_eq!(
            self.entries.iter().map(String::len).sum::<usize>(),
            self.bytes,
            "history byte accounting"
        );
        assert!(n <= MAX_ENTRIES, "history has {n} entries");
        assert!(
            self.bytes <= MAX_BYTES || n == 1,
            "history over {MAX_BYTES} bytes with {n} entries"
        );
        assert!(self.at <= n, "history position {} past {n}", self.at);
        for (i, e) in self.entries.iter().enumerate() {
            assert!(!e.is_empty(), "empty history entry {i}");
            assert!(!e.contains('\r'), "history entry {i} has \\r");
            assert!(
                i == 0 || self.entries[i - 1] != *e,
                "adjacent duplicate history entry {i}"
            );
        }
    }
}

/// Reverse incremental search state (`Ctrl+R`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    query: String,
    /// `(entry, byte offset of the match)`.
    hit: Option<(usize, usize)>,
    failed: bool,
}

impl Search {
    /// The query typed so far.
    pub fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn into_query(self) -> String {
        self.query
    }

    /// `(entry index, byte offset of the match in it)`, if anything matched.
    pub fn hit(&self) -> Option<(usize, usize)> {
        self.hit
    }

    /// The last search step found nothing (the previous hit stays shown).
    pub fn failed(&self) -> bool {
        self.failed
    }

    fn found(&mut self, r: Option<(usize, usize)>) {
        match r {
            Some(h) => {
                self.hit = Some(h);
                self.failed = false;
            }
            None => self.failed = true,
        }
    }

    /// Extend the query; the hit stays if it still matches, else an older one.
    pub(crate) fn push(&mut self, h: &History, s: &str) {
        self.query.push_str(s);
        let from = self.hit.map_or(h.len(), |(i, _)| i + 1);
        self.found(h.find_back(&self.query, from));
    }

    /// Next older match of the same query.
    pub(crate) fn older(&mut self, h: &History) {
        let from = self.hit.map_or(h.len(), |(i, _)| i);
        self.found(h.find_back(&self.query, from));
    }

    /// Drop the last character of the query and search again from the newest.
    pub(crate) fn pop(&mut self, h: &History) {
        self.query.pop();
        self.hit = None;
        self.failed = false;
        if !self.query.is_empty() {
            self.found(h.find_back(&self.query, h.len()));
        }
    }

    /// Assert the hit is a real match.
    pub(crate) fn check(&self, h: &History) {
        if let Some((i, at)) = self.hit {
            let e = h
                .get(i)
                .unwrap_or_else(|| panic!("search hit {i} past history"));
            assert!(
                e.get(at..)
                    .is_some_and(|rest| rest.starts_with(&self.query))
                    || self.failed,
                "search hit {i}@{at} does not match {:?}",
                self.query
            );
        }
    }
}
