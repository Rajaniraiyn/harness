//! Writing `.git/index` files (cargo feature `testing`): in-memory
//! repositories for the simulator and inputs for the parser's properties.

use alloc::vec::Vec;

use crate::Hash;
use crate::index::{EXTENDED, INTENT_TO_ADD, MODE_DIR, SKIP_WORKTREE};

/// Mode of a regular, non-executable file.
pub const MODE_FILE: u32 = 0o100_644;
/// Mode of a sparse-index directory entry.
pub const MODE_SPARSE_DIR: u32 = MODE_DIR;

/// One index entry to write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Path bytes (git stores raw bytes; may be non-UTF-8).
    pub path: Vec<u8>,
    /// File mode ([`MODE_FILE`], [`MODE_SPARSE_DIR`], …).
    pub mode: u32,
    /// Merge stage 0–3.
    pub stage: u8,
    /// Extended flag: left out of the work tree by sparse checkout (v3+).
    pub skip_worktree: bool,
    /// Extended flag: `git add -N` (v3+).
    pub intent_to_add: bool,
}

impl Entry {
    /// A regular file at stage 0.
    pub fn file(path: &str) -> Self {
        Self {
            path: path.as_bytes().to_vec(),
            mode: MODE_FILE,
            stage: 0,
            skip_worktree: false,
            intent_to_add: false,
        }
    }
}

/// An index to write: entries are written in the order given (sort them
/// for a valid index), then the extensions, then a zero checksum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Writer {
    /// Format version (2, 3 or 4; others are written as asked, for tests).
    pub version: u32,
    /// Object format (hash length of entries and trailer).
    pub hash: Hash,
    /// Entries in write order.
    pub entries: Vec<Entry>,
    /// Extensions `(signature, body)` after the entries.
    pub extensions: Vec<([u8; 4], Vec<u8>)>,
}

impl Writer {
    /// An empty index of `version` and `hash`.
    pub fn new(version: u32, hash: Hash) -> Self {
        Self {
            version,
            hash,
            entries: Vec::new(),
            extensions: Vec::new(),
        }
    }

    /// Serialize. Extended flag words are written only for v3+.
    pub fn write(&self) -> Vec<u8> {
        let sha = self.hash.id_len();
        let mut d = b"DIRC".to_vec();
        d.extend(self.version.to_be_bytes());
        d.extend((self.entries.len() as u32).to_be_bytes());
        let mut prev: &[u8] = &[];
        for e in &self.entries {
            let start = d.len();
            d.extend([0u8; 24]);
            d.extend(e.mode.to_be_bytes());
            d.extend([0u8; 12]);
            d.extend(core::iter::repeat_n(0xabu8, sha));
            let ext = self.version >= 3 && (e.skip_worktree || e.intent_to_add);
            let mut flags = (u16::from(e.stage & 3) << 12) | e.path.len().min(0xfff) as u16;
            if ext {
                flags |= EXTENDED;
            }
            d.extend(flags.to_be_bytes());
            if ext {
                let mut word = 0u16;
                if e.skip_worktree {
                    word |= SKIP_WORKTREE;
                }
                if e.intent_to_add {
                    word |= INTENT_TO_ADD;
                }
                d.extend(word.to_be_bytes());
            }
            if self.version == 4 {
                let common = prev.iter().zip(&e.path).take_while(|(a, b)| a == b).count();
                varint(prev.len() - common, &mut d);
                d.extend(&e.path[common..]);
                d.push(0);
                prev = &e.path;
            } else {
                d.extend(&e.path);
                let padded = start + ((d.len() - start + 8) & !7);
                d.resize(padded, 0);
            }
        }
        for (sig, body) in &self.extensions {
            d.extend(sig);
            d.extend((body.len() as u32).to_be_bytes());
            d.extend(body);
        }
        d.extend(core::iter::repeat_n(0u8, sha));
        d
    }
}

/// git's offset varint (the inverse of the reader's).
pub fn varint(mut v: usize, out: &mut Vec<u8>) {
    let mut buf = [0u8; 16];
    let mut i = buf.len() - 1;
    buf[i] = (v & 0x7f) as u8;
    v >>= 7;
    while v != 0 {
        v -= 1;
        i -= 1;
        buf[i] = 0x80 | (v & 0x7f) as u8;
        v >>= 7;
    }
    out.extend(&buf[i..]);
}

/// A valid index (`version`, `hash`) listing `paths` as regular files:
/// sorted by bytes and deduplicated, as git writes them.
pub fn index_of(version: u32, hash: Hash, paths: &[&str]) -> Vec<u8> {
    let mut sorted: Vec<&str> = paths.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut w = Writer::new(version, hash);
    w.entries = sorted.into_iter().map(Entry::file).collect();
    w.write()
}

/// A v2 SHA-1 index of `paths` (see [`index_of`]).
pub fn index(paths: &[&str]) -> Vec<u8> {
    index_of(2, Hash::Sha1, paths)
}
