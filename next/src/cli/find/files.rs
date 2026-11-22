//! Immutable listings of a git index, and the fuzzy search over them.

use crate::cli::find::{Error, Stamp};
use std::num::NonZeroUsize;

/// Immutable snapshot of one index's candidates (files and their folders).
///
/// Never mutated after construction; share as `Arc<Files>`. The fields are placeholders until U12.
#[derive(Debug)]
pub(crate) struct Files {
    /// Placeholder path arena. U12 replaces it with the entry table.
    #[expect(dead_code, reason = "Phase 0 placeholder; U12 replaces the path arena")]
    paths: Box<[u8]>,
    stamp: Option<Stamp>,
}

/// One candidate in a [`Files`] listing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry<'a> {
    /// The index's exact path bytes: the entry's identity, which may be non-UTF-8.
    pub(crate) raw: &'a [u8],
    /// The display form of `raw` (lossy for non-UTF-8 paths).
    pub(crate) path: &'a str,
    /// Whether the candidate is a folder derived from file paths.
    pub(crate) is_dir: bool,
}

/// A ranked [`Entry`] returned by [`Files::search`].
#[derive(Clone, Debug)]
pub(crate) struct Hit<'a> {
    /// The matched candidate.
    pub(crate) entry: Entry<'a>,
    /// Higher is better; ties are broken deterministically.
    pub(crate) score: u32,
    /// Positions in `entry.path` that matched the query, ascending, for highlighting.
    pub(crate) marks: &'a [u32],
}

/// Per-caller search state: the query cache (32 queries, reused for 5 s) and the boosted paths.
///
/// Not shared between callers. Fields are placeholders until U12.
#[derive(Debug, Default)]
pub(crate) struct Scratch {}

impl Files {
    /// The stamp recorded when this listing was loaded (compare with
    /// [`Repo::stamp`](crate::cli::find::Repo::stamp)); `None` for [`Files::parse`]d bytes.
    pub(crate) fn stamp(&self) -> Option<Stamp> {
        self.stamp
    }

    /// Parses git index bytes (versions 2–4) into a listing.
    ///
    /// Expansion is bounded against hostile input (path prefixes, offsets), so a small index
    /// cannot force unbounded allocation.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] for malformed bytes; [`Error::Unsupported`] for a version outside 2–4.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn parse(index: &[u8]) -> Result<Files, Error> {
        todo!("U12: parse index v2-v4 with the hostile-expansion bound")
    }

    /// The number of candidates, files and folders together.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn len(&self) -> usize {
        todo!("U12: entry count")
    }

    /// Whether the listing has no candidates.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn is_empty(&self) -> bool {
        todo!("U12: empty check")
    }

    /// Iterates every candidate, files and folders alike.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    #[expect(clippy::unused_self, reason = "Phase 0 stub (U12)")]
    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = Entry<'_>> + '_ {
        todo!("U12: iterate candidates") as std::iter::Empty<Entry<'_>>
    }

    /// Fuzzy-searches the candidates, returning at most `limit` hits, best first.
    ///
    /// Smart-case subsequence matching with the fzf-v2 scorer. Results and the query cache live
    /// in `scratch`, so a longer query rescans only the previous matches.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    #[expect(clippy::unused_self, reason = "Phase 0 stub (U12)")]
    pub(crate) fn search<'a>(
        &'a self,
        query: &str,
        limit: NonZeroUsize,
        scratch: &'a mut Scratch,
    ) -> impl Iterator<Item = Hit<'a>> + use<'a> {
        todo!("U12: fuzzy search with scratch cache") as std::iter::Empty<Hit<'a>>
    }
}

impl Scratch {
    /// Boosts `path` so later searches rank it higher; the most recently boosted paths win.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn boost(&mut self, path: &str) {
        todo!("U12: promote path in the boost list")
    }
}
